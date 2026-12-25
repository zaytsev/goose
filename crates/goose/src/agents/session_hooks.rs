use anyhow::Result;

use crate::agents::StateMachineServices;
use crate::conversation::message::{ActionRequiredData, Message, MessageContent};
use crate::hooks::{HookContext, HookEvent};
use crate::session::Session;

const ENTRY_HOOK_NOTE_SCOPE: &str = "entry_hook";
const SESSION_START_NOTE: &str = "session_start";

/// Records that a client fired `SessionStart` when it opened the session, so the first
/// prompt does not fire it again. Hidden from the user when the hooks printed no banner.
pub(crate) fn session_start_message(banners: &[String]) -> Message {
    let mut message = Message::assistant();
    if !banners.is_empty() {
        message = message.with_text(banners.join("\n"));
    }
    let mut message = message.with_visibility(!banners.is_empty(), false);
    message
        .metadata
        .set_operation_note(ENTRY_HOOK_NOTE_SCOPE, SESSION_START_NOTE, true.into());
    message
}

fn is_session_start_message(message: &Message) -> bool {
    message
        .metadata
        .operation_note(ENTRY_HOOK_NOTE_SCOPE, SESSION_START_NOTE)
        .is_some()
}

fn is_user_prompt(message: &Message) -> bool {
    message.role == rmcp::model::Role::User && !message.is_tool_response()
}

fn session_context(event: HookEvent, session: &Session) -> HookContext {
    let context = HookContext::new(event, &session.id)
        .with_working_dir(session.working_dir.to_string_lossy());
    match &session.parent_session_id {
        Some(parent) => context.with_parent_session_id(parent),
        None => context,
    }
}

impl StateMachineServices {
    async fn hook_context(&self, event: HookEvent, session_id: &str) -> HookContext {
        match self.session_manager.get_session(session_id, false).await {
            Ok(session) => session_context(event, &session),
            Err(_) => HookContext::new(event, session_id),
        }
    }

    /// Emit a lifecycle hook event with no extra context. Useful for events
    /// that have no matcher (e.g. `SessionStart`, `SessionEnd`).
    pub async fn emit_hook(&self, event: HookEvent, session_id: &str) {
        if !self.hook_manager.has_hooks(event) {
            return;
        }
        self.hook_manager
            .emit(event, self.hook_context(event, session_id).await)
            .await;
    }

    pub async fn emit_session_end(&self, session_id: &str, reason: Option<&str>) {
        let event = HookEvent::SessionEnd;
        if !self.hook_manager.has_hooks(event) {
            return;
        }
        let context = self.hook_context(event, session_id).await;
        let context = match reason {
            Some(reason) => context.with_reason(reason),
            None => context,
        };
        self.hook_manager.emit(event, context).await;
    }

    /// Fires `SessionStart` for a client opening the session and returns the hooks'
    /// banners, which the client shows before the first prompt.
    pub async fn emit_session_start(
        &self,
        session_id: &str,
        source: Option<&str>,
    ) -> Result<Vec<String>> {
        let event = HookEvent::SessionStart;
        if !self.hook_manager.has_hooks(event) {
            return Ok(Vec::new());
        }
        let context = self.hook_context(event, session_id).await;
        let context = match source {
            Some(source) => context.with_source(source),
            None => context,
        };
        let banners = self
            .hook_manager
            .emit_collecting_banners(event, context)
            .await;
        self.session_manager
            .add_message(session_id, &session_start_message(&banners))
            .await?;
        Ok(banners)
    }

    pub(crate) async fn emit_hooks_for_saved_prompt(&self, session_id: &str) -> Result<()> {
        if !self.hook_manager.has_hooks(HookEvent::SessionStart)
            && !self.hook_manager.has_hooks(HookEvent::UserPromptSubmit)
        {
            return Ok(());
        }
        let session = self.session_manager.get_session(session_id, true).await?;
        let Some((prompt, earlier)) = session
            .conversation
            .as_ref()
            .and_then(|conversation| conversation.messages().split_last())
        else {
            return Ok(());
        };
        if !is_user_prompt(prompt) {
            return Ok(());
        }
        if !earlier.iter().any(|message| {
            is_session_start_message(message)
                || (is_user_prompt(message) && message.is_user_visible())
        }) {
            self.hook_manager
                .emit(
                    HookEvent::SessionStart,
                    session_context(HookEvent::SessionStart, &session).with_source("startup"),
                )
                .await;
        }
        let contexts = self
            .emit_user_prompt_submit(&session, prompt.agent_visible_content().as_concat_text())
            .await;
        if !contexts.is_empty() {
            let context = Message::user()
                .with_text(contexts.join("\n\n"))
                .agent_only();
            self.session_manager
                .add_message(session_id, &context)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn emit_user_prompt_submit(
        &self,
        session: &Session,
        prompt: String,
    ) -> Vec<String> {
        if prompt.is_empty() {
            return Vec::new();
        }
        self.hook_manager
            .emit_collecting_context(
                HookEvent::UserPromptSubmit,
                session_context(HookEvent::UserPromptSubmit, session).with_message(prompt),
            )
            .await
    }

    pub(crate) async fn emit_action_required_hooks(&self, session_id: &str, message: &Message) {
        let has_action_required = message.content.iter().any(|content| {
            matches!(
                content,
                MessageContent::ActionRequired(action)
                    if matches!(
                        action.data,
                        ActionRequiredData::ToolConfirmation { .. }
                            | ActionRequiredData::Elicitation { .. }
                    )
            )
        });
        if !has_action_required {
            return;
        }
        let Ok(session) = self.session_manager.get_session(session_id, false).await else {
            return;
        };
        for content in &message.content {
            let MessageContent::ActionRequired(action) = content else {
                continue;
            };
            match &action.data {
                ActionRequiredData::ToolConfirmation {
                    id,
                    tool_name,
                    arguments,
                    prompt,
                } => {
                    let mut context = session_context(HookEvent::PermissionRequest, &session)
                        .with_tool(
                            tool_name.clone(),
                            Some(serde_json::Value::Object(arguments.clone())),
                        )
                        .with_tool_call_id(id);
                    if let Some(prompt) = prompt {
                        context = context.with_message(prompt.clone());
                    }
                    self.hook_manager
                        .emit(HookEvent::PermissionRequest, context)
                        .await;
                }
                ActionRequiredData::Elicitation { message, .. } => {
                    let context = session_context(HookEvent::Notification, &session)
                        .with_notification_type("elicitation_dialog")
                        .with_message(message.clone());
                    self.hook_manager
                        .emit(HookEvent::Notification, context)
                        .await;
                }
                _ => {}
            }
        }
    }
}
