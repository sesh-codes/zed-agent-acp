//! One conversation: Zed's thread on one side, `session/update`s on the other.

use std::cell::{Cell, RefCell};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use acp_thread::{
    AcpThread, AcpThreadEvent, AgentModelList, AgentModelSelector, AgentThreadEntry,
    AssistantMessageChunk, PermissionOptions, PermissionRequestId, PlanContent,
    SelectedPermissionOutcome, ToolCall, ToolCallContent, ToolCallStatus,
};
use agent::Thread;
use agent_client_protocol::v2::schema as acp_v2;
use agent_settings::{AgentProfile, AgentProfileId};
use anyhow::{Result, anyhow};
use gpui::{App, AsyncApp, Entity, Subscription};
use serde_json::{Value, json};

use crate::rpc::Peer;

/// Changes are sent this often at most, as a reply streams in word by word.
const FLUSH_EVERY: Duration = Duration::from_millis(60);

pub struct Session {
    pub id: String,
    pub thread: Entity<AcpThread>,
    /// The agent's side of it: the model, the profile and the effort.
    pub native: Entity<Thread>,
    pub models: Rc<dyn AgentModelSelector>,
    cwd: PathBuf,
    peer: Peer,
    asks_forms: bool,
    sent: RefCell<Sent>,
    flushing: Cell<bool>,
    /// Off until the client has the session's id, and while it's replayed.
    live: Cell<bool>,
    subscriptions: RefCell<Vec<Subscription>>,
}

/// What the client has been told, to send only what changed.
#[derive(Default)]
struct Sent {
    entries: Vec<SentEntry>,
    title: Option<String>,
    usage: Value,
    plan: Value,
    commands: Value,
    options: Value,
}

enum SentEntry {
    /// How much of each piece of a reply went out.
    Assistant(Vec<usize>),
    Tool(Value),
    Other,
}

impl Session {
    pub fn new(
        thread: Entity<AcpThread>,
        native: Entity<Thread>,
        models: Rc<dyn AgentModelSelector>,
        cwd: PathBuf,
        peer: Peer,
        asks_forms: bool,
        cx: &mut App,
    ) -> Rc<Self> {
        let session = Rc::new(Self {
            id: thread.read(cx).session_id().0.to_string(),
            thread: thread.clone(),
            native,
            models,
            cwd,
            peer,
            asks_forms,
            sent: RefCell::default(),
            flushing: Cell::new(false),
            live: Cell::new(false),
            subscriptions: RefCell::default(),
        });
        session.follow(&thread, true, cx);
        // Models come and go as keys are found and lists arrive.
        if let Some(mut changes) = session.models.watch(cx) {
            let weak = Rc::downgrade(&session);
            cx.spawn(async move |cx| {
                while changes.changed().await.is_ok() {
                    let Some(session) = weak.upgrade() else { break };
                    session.send_options(cx).await;
                }
            })
            .detach();
        }
        session
    }

    /// Listens to a thread, and to the subagents it starts: only their questions matter here, as
    /// their result comes back in the tool call that started them.
    fn follow(self: &Rc<Self>, thread: &Entity<AcpThread>, is_main: bool, cx: &mut App) {
        let weak = Rc::downgrade(self);
        let subscription = cx.subscribe(thread, move |thread, event, cx| {
            let Some(session) = weak.upgrade() else {
                return;
            };
            match event {
                AcpThreadEvent::ToolAuthorizationRequested(id) => session.ask(thread, *id, cx),
                AcpThreadEvent::ElicitationRequested(id) => {
                    session.ask_form(thread, id.clone(), cx)
                }
                AcpThreadEvent::SubagentSpawned(id) => {
                    if let Some(subagent) = thread.read(cx).subagent(id).cloned() {
                        session.follow(&subagent, false, cx);
                    }
                }
                AcpThreadEvent::EntriesRemoved(range) if is_main => {
                    let mut sent = session.sent.borrow_mut();
                    let end = range.end.min(sent.entries.len());
                    if range.start < end {
                        sent.entries.drain(range.start..end);
                    }
                }
                _ if is_main => session.flush_soon(cx),
                _ => {}
            }
        });
        self.subscriptions.borrow_mut().push(subscription);
    }

    /// The client knows this session now. `replay` sends it the conversation so far.
    pub fn go_live(self: &Rc<Self>, replay: bool, cx: &mut App) {
        if replay {
            self.live.set(true);
            self.flush(true, cx);
        } else {
            // What's there already is known, or isn't wanted.
            self.flush(false, cx);
            self.live.set(true);
        }
        self.flush(false, cx);
    }

    fn flush_soon(self: &Rc<Self>, cx: &mut App) {
        if self.flushing.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        cx.spawn(async move |cx| {
            cx.background_executor().timer(FLUSH_EVERY).await;
            if let Some(session) = weak.upgrade() {
                session.flushing.set(false);
                cx.update(|cx| session.flush(false, cx));
            }
        })
        .detach();
    }

    /// Sends everything new. The person's own messages only as history: the client wrote the rest.
    pub fn flush(&self, replay: bool, cx: &App) {
        let thread = self.thread.read(cx);
        let mut sent = self.sent.borrow_mut();
        for (index, entry) in thread.entries().iter().enumerate() {
            if sent.entries.len() <= index {
                sent.entries.push(match entry {
                    AgentThreadEntry::AssistantMessage(_) => SentEntry::Assistant(Vec::new()),
                    AgentThreadEntry::ToolCall(_) => SentEntry::Tool(Value::Null),
                    AgentThreadEntry::UserMessage(message) => {
                        if replay {
                            for block in message.content.source_blocks() {
                                if let Ok(content) = serde_json::to_value(block) {
                                    self.update(json!({
                                        "sessionUpdate": "user_message_chunk",
                                        "content": content,
                                    }));
                                }
                            }
                        }
                        SentEntry::Other
                    }
                    _ => SentEntry::Other,
                });
            }
            match (entry, &mut sent.entries[index]) {
                (AgentThreadEntry::AssistantMessage(message), SentEntry::Assistant(lengths)) => {
                    for (piece, chunk) in message.chunks.iter().enumerate() {
                        let (kind, content) = match chunk {
                            AssistantMessageChunk::Message { block, .. } => {
                                ("agent_message_chunk", block)
                            }
                            AssistantMessageChunk::Thought { block, .. } => {
                                ("agent_thought_chunk", block)
                            }
                        };
                        let text: String = content
                            .source_blocks()
                            .iter()
                            .filter_map(|block| match block {
                                acp_v2::ContentBlock::Text(text) => Some(text.text.as_str()),
                                _ => None,
                            })
                            .collect();
                        if lengths.len() <= piece {
                            lengths.push(0);
                        }
                        if let Some(new) = text.get(lengths[piece]..)
                            && !new.is_empty()
                        {
                            self.update(json!({
                                "sessionUpdate": kind,
                                "content": { "type": "text", "text": new },
                            }));
                        }
                        lengths[piece] = text.len();
                    }
                }
                (AgentThreadEntry::ToolCall(call), SentEntry::Tool(last)) => {
                    let mut now = self.tool_call(call, cx);
                    if *last == now {
                        continue;
                    }
                    let is_new = last.is_null();
                    *last = now.clone();
                    now["sessionUpdate"] = if is_new {
                        "tool_call"
                    } else {
                        "tool_call_update"
                    }
                    .into();
                    self.update(now);
                }
                _ => {}
            }
        }

        let title = thread.title().map(|title| title.to_string());
        if title != sent.title && title.is_some() {
            self.update(json!({ "sessionUpdate": "session_info_update", "title": title }));
            sent.title = title;
        }
        if let Some(usage) = thread.token_usage() {
            let usage = json!({
                "sessionUpdate": "usage_update",
                "used": usage.used_tokens, "size": usage.max_tokens,
            });
            if usage != sent.usage {
                self.update(usage.clone());
                sent.usage = usage;
            }
        }
        if let Some(plan) = thread.plan()
            && let PlanContent::Items(items) = &plan.content
        {
            let entries: Vec<Value> = items
                .iter()
                .filter_map(|item| serde_json::to_value(&item.source).ok())
                .collect();
            let plan = json!({ "sessionUpdate": "plan", "entries": entries });
            if plan != sent.plan && !(entries_empty(&plan) && sent.plan.is_null()) {
                self.update(plan.clone());
                sent.plan = plan;
            }
        }
        let commands = json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": thread.available_commands(),
        });
        if self.live.get() && commands != sent.commands {
            self.update(commands.clone());
            sent.commands = commands;
        }
    }

    fn update(&self, update: Value) {
        if self.live.get() {
            self.peer.notify(
                "session/update",
                json!({ "sessionId": self.id, "update": update }),
            );
        }
    }

    // MARK: Tool calls

    fn tool_call(&self, call: &ToolCall, cx: &App) -> Value {
        let status = call.status();
        // A file being written would go out whole for every word of it.
        let is_settled = !matches!(status, ToolCallStatus::Pending | ToolCallStatus::InProgress);
        let content: Vec<Value> = call
            .content()
            .iter()
            .filter(|content| {
                is_settled
                    || !matches!(
                        content,
                        ToolCallContent::Diff(_) | ToolCallContent::LegacyDiff { .. }
                    )
            })
            .filter_map(|content| self.tool_content(content, cx))
            .collect();
        let mut value = json!({
            "toolCallId": call.id.0.to_string(),
            "title": call.label.read(cx).source().to_string(),
            "kind": kind(call.kind()),
            "status": match status {
                ToolCallStatus::Pending
                | ToolCallStatus::WaitingForConfirmation
                | ToolCallStatus::Paused => "pending",
                ToolCallStatus::InProgress => "in_progress",
                ToolCallStatus::Completed => "completed",
                ToolCallStatus::Failed
                | ToolCallStatus::Rejected
                | ToolCallStatus::Canceled => "failed",
            },
            "content": content,
            "locations": call.locations.iter().map(|location| {
                let mut value = json!({ "path": self.absolute(&location.path) });
                if let Some(line) = location.line {
                    value["line"] = line.into();
                }
                value
            }).collect::<Vec<_>>(),
        });
        if let Some(input) = &call.raw_input {
            value["rawInput"] = input.clone();
        }
        if let Some(output) = &call.raw_output {
            value["rawOutput"] = output.clone();
        }
        value
    }

    fn tool_content(&self, content: &ToolCallContent, cx: &App) -> Option<Value> {
        let text = match content {
            ToolCallContent::Diff(diff) | ToolCallContent::LegacyDiff { diff, .. } => {
                let diff = diff.read(cx);
                let old = diff.base_text().to_string();
                let new = changed_text(&diff.to_markdown(cx))?;
                return Some(json!({
                    "type": "diff",
                    "path": self.absolute(Path::new(&diff.file_path(cx)?)),
                    "oldText": if old.is_empty() { Value::Null } else { old.into() },
                    "newText": new,
                }));
            }
            ToolCallContent::Terminal { terminal, .. } => {
                let output = terminal.read(cx).current_output(cx).output;
                format!("```\n{}\n```", output.trim_end())
            }
            content => content.to_markdown(cx),
        };
        (!text.trim().is_empty())
            .then(|| json!({ "type": "content", "content": { "type": "text", "text": text } }))
    }

    /// Zed names files from the project's folder on, as in `sesh/README.md`.
    fn absolute(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            return path.to_owned();
        }
        let mut parts = path.components();
        match parts.next() {
            Some(Component::Normal(first)) if Some(first) == self.cwd.file_name() => {
                self.cwd.join(parts.as_path())
            }
            _ => self.cwd.join(path),
        }
    }

    // MARK: Questions

    /// Asks before a tool runs, and gives Zed the answer.
    fn ask(self: &Rc<Self>, thread: Entity<AcpThread>, id: PermissionRequestId, cx: &mut App) {
        let request = thread.read(cx).permission_request(id).and_then(|request| {
            let choices = choices(request.legacy_options()?);
            let (_, call) = thread.read(cx).tool_call(request.legacy_tool_call_id()?)?;
            Some((choices, self.tool_call(call, cx)))
        });
        let Some((choices, call)) = request else {
            thread.update(cx, |thread, cx| thread.cancel_permission_request(id, cx));
            return;
        };
        self.flush(false, cx);
        let answer = self.peer.request(
            "session/request_permission",
            json!({
                "sessionId": self.id,
                "toolCall": call,
                "options": choices.iter().map(|(option, name)| json!({
                    "optionId": option.option_id.0.to_string(),
                    "name": name,
                    "kind": option.kind,
                })).collect::<Vec<_>>(),
            }),
        );
        cx.spawn(async move |cx| {
            let answer = answer.await.ok().flatten().unwrap_or_default();
            let chosen = answer["outcome"]["optionId"].as_str().and_then(|chosen| {
                choices
                    .iter()
                    .find(|(option, _)| option.option_id.0.as_ref() == chosen)
            });
            thread.update(cx, |thread, cx| match chosen {
                Some((option, _)) => thread.authorize_permission_request(
                    id,
                    SelectedPermissionOutcome::new(option.option_id.clone(), option.kind.clone()),
                    cx,
                ),
                None => thread.cancel_permission_request(id, cx),
            });
        })
        .detach();
    }

    /// A question of the agent's with a form to answer it in.
    fn ask_form(
        self: &Rc<Self>,
        thread: Entity<AcpThread>,
        id: acp_thread::ElicitationEntryId,
        cx: &mut App,
    ) {
        let form = thread
            .read(cx)
            .elicitation(&id)
            .and_then(|(_, form)| serde_json::to_value(&form.request).ok())
            .filter(|_| self.asks_forms);
        let Some(mut form) = form else {
            thread.update(cx, |thread, cx| thread.cancel_elicitation(&id, cx));
            return;
        };
        form["sessionId"] = self.id.clone().into();
        let answer = self.peer.request("elicitation/create", form);
        cx.spawn(async move |cx| {
            let answer = answer
                .await
                .ok()
                .flatten()
                .and_then(|answer| serde_json::from_value(answer).ok());
            thread.update(cx, |thread, cx| match answer {
                Some(answer) => thread.respond_to_elicitation(&id, answer, cx),
                None => thread.cancel_elicitation(&id, cx),
            });
        })
        .detach();
    }

    // MARK: Settings

    /// The session's `configOptions`: Zed's profile, the model and how hard it thinks.
    pub async fn options(&self, cx: &mut AsyncApp) -> Value {
        let list = cx.update(|cx| self.models.list_models(cx)).await.ok();
        let selected = cx.update(|cx| self.models.selected_model(cx)).await.ok();
        cx.update(|cx| {
            let native = self.native.read(cx);
            let profiles: Vec<Value> = AgentProfile::available_profiles(cx)
                .iter()
                .map(|(id, name)| json!({ "value": id.as_str(), "name": name.to_string() }))
                .collect();
            let mut options = vec![select(
                "mode",
                "Profile",
                "mode",
                native.profile().as_str(),
                profiles.into(),
            )];
            if let (Some(list), Some(selected)) = (list, selected) {
                options.push(select(
                    "model",
                    "Model",
                    "model",
                    selected.id.as_str(),
                    models(&list),
                ));
            }
            if let Some(model) = native.model() {
                let levels = model.supported_effort_levels();
                let current = native
                    .thinking_effort()
                    .cloned()
                    .or_else(|| Some(model.default_effort_level()?.value.to_string()));
                if let Some(current) = current
                    && !levels.is_empty()
                {
                    let levels: Vec<Value> = levels
                        .iter()
                        .map(|level| json!({ "value": level.value.as_ref(), "name": level.name.as_ref() }))
                        .collect();
                    options.push(select(
                        "effort",
                        "Thinking",
                        "thought_level",
                        &current,
                        levels.into(),
                    ));
                }
            }
            options.into()
        })
    }

    /// Changes one of them, for this session alone: Zed's own default stays as it is.
    pub async fn set_option(&self, id: &str, value: &str, cx: &mut AsyncApp) -> Result<()> {
        cx.update(|cx| self.models.mark_thread_only(cx));
        match id {
            "mode" => cx.update(|cx| {
                let profile = AgentProfileId(value.into());
                anyhow::ensure!(
                    AgentProfile::available_profiles(cx).contains_key(&profile),
                    "there's no profile {value}"
                );
                self.native
                    .update(cx, |native, cx| native.set_profile(profile, cx));
                Ok(())
            }),
            "model" => {
                let model = acp_thread::AgentModelId::new(value.to_owned());
                cx.update(|cx| self.models.select_model(model, cx)).await
            }
            "effort" => {
                self.native.update(cx, |native, cx| {
                    native.set_thinking_effort(Some(value.to_owned()), cx);
                    native.set_thinking_enabled(true, cx);
                });
                Ok(())
            }
            _ => Err(anyhow!("there's no setting {id}")),
        }
    }

    pub async fn send_options(&self, cx: &mut AsyncApp) {
        let options = self.options(cx).await;
        if self.live.get() && self.sent.borrow().options != options {
            self.sent.borrow_mut().options = options.clone();
            self.update(json!({
                "sessionUpdate": "config_option_update", "configOptions": options,
            }));
        }
    }
}

fn select(id: &str, name: &str, category: &str, current: &str, options: Value) -> Value {
    json!({
        "id": id, "name": name, "category": category,
        "type": "select", "currentValue": current, "options": options,
    })
}

fn models(list: &AgentModelList) -> Value {
    let models = |models: &Vec<acp_thread::AgentModelInfo>| -> Vec<Value> {
        models
            .iter()
            .filter(|model| model.disabled.is_none())
            .map(|model| json!({ "value": model.id.as_str(), "name": model.name.to_string() }))
            .collect()
    };
    match list {
        AgentModelList::Flat(list) => models(list).into(),
        AgentModelList::Grouped(groups) => groups
            .iter()
            .map(|(name, list)| {
                json!({
                    "group": name.0.to_string(), "name": name.0.to_string(),
                    "options": models(list),
                })
            })
            .collect::<Vec<_>>()
            .into(),
    }
}

/// The answers offered for a permission, without those that write to the person's Zed settings.
fn choices(options: &PermissionOptions) -> Vec<(acp_v2::PermissionOption, String)> {
    let is_left_out = |option: &acp_v2::PermissionOption| {
        let id = option.option_id.0.as_ref();
        id.starts_with("always_")
            || id == acp_thread::SandboxPermission::AllowAlways.as_id()
            // Trying the sandbox again: Zed calls it a rejection for good, and so would a client.
            || id == acp_thread::SANDBOX_FALLBACK_RETRY_OPTION_ID
    };
    match options {
        PermissionOptions::Flat(options) => options
            .iter()
            .filter(|option| !is_left_out(option))
            .map(|option| (option.clone(), option.name.to_string()))
            .collect(),
        PermissionOptions::Dropdown(choices)
        | PermissionOptions::DropdownWithPatterns { choices, .. } => choices
            .iter()
            .flat_map(|choice| [(&choice.allow, "Allow"), (&choice.deny, "Reject")])
            .filter(|(option, _)| !is_left_out(option))
            .map(|(option, name)| (option.clone(), name.to_owned()))
            .collect(),
    }
}

fn kind(kind: &acp_v2::ToolKind) -> String {
    const KNOWN: [&str; 10] = [
        "read",
        "edit",
        "delete",
        "move",
        "search",
        "execute",
        "think",
        "fetch",
        "switch_mode",
        "other",
    ];
    serde_json::to_value(kind)
        .ok()
        .and_then(|kind| kind.as_str().map(str::to_owned))
        .filter(|kind| KNOWN.contains(&kind.as_str()))
        .unwrap_or_else(|| "other".into())
}

/// The new text in `Diff::to_markdown`, the one place Zed gives it whole.
fn changed_text(markdown: &str) -> Option<String> {
    let (_, text) = markdown.split_once("\n```\n")?;
    Some(text.strip_suffix("\n```\n")?.to_owned())
}

fn entries_empty(plan: &Value) -> bool {
    plan["entries"].as_array().is_none_or(Vec::is_empty)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_the_new_text_out_of_a_diff() {
        let markdown = "Diff: a/b.md\n```\n# Title\n```\ncode\n```\nend\n```\n";
        assert_eq!(
            changed_text(markdown).as_deref(),
            Some("# Title\n```\ncode\n```\nend")
        );
        assert_eq!(changed_text("nothing"), None);
    }

    #[test]
    fn names_only_tool_kinds_the_protocol_has() {
        assert_eq!(kind(&acp_v2::ToolKind::Execute), "execute");
    }
}
