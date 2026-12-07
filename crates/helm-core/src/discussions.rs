//! Discussions (`docs/specs/M5-agents.md` §7): a conversation where 2-5
//! members talk a topic through in rounds and a chair sums it up. Every
//! speaker runs in a read-only child conversation; what they say is kept
//! in the discussion itself as speeches.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use helm_agents::find_adapter;
use helm_protocol::core::{
    CancelTurn, CoreEvent, RpcError, SendMessage, TurnStarted,
};
use helm_protocol::discussion::{
    Discussion, EVERYONE, KEEP_MARK, MAX_ROUNDS, MAX_SPEAKERS, MIN_SPEAKERS,
    NewDiscussion, Speaker, Speech,
};
use helm_protocol::model::{
    ChatContent, ChatItem, Conversation, ConversationId, ConversationKind,
    ConversationStatus, NewConversation,
};
use helm_store::{Store, now_ms};
use tokio::sync::broadcast;
use tokio::task::AbortHandle;

use crate::profiles::{checked, locked_options};
use crate::session::Sessions;

/// Longest speaker name, in characters.
const MAX_NAME: usize = 60;
/// Longest speaker role, in characters.
const MAX_ROLE: usize = 2000;
/// How often a speaker's status is read again when no turn end came.
const TURN_CHECK: Duration = Duration::from_secs(30);

/// What a member is asked in one round of a cycle (§7.2 step 2).
struct RoundPrompt<'a> {
    discussion: &'a Discussion,
    speaker: &'a Speaker,
    round: u32,
    /// What the user said since the last round.
    notes: &'a [String],
    /// Everyone's answers in the round before.
    before: Option<&'a [(String, String)]>,
}

impl fmt::Display for RoundPrompt<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            discussion,
            speaker,
            round,
            ..
        } = self;
        writeln!(
            f,
            "You take part in a round-table discussion as \"{}\". Do not \
             change files.",
            speaker.name
        )?;
        let role = speaker.role.trim();
        if !role.is_empty() {
            writeln!(f, "Your role: {role}")?;
        }
        writeln!(f, "\nTopic: {}", discussion.topic)?;
        writeln!(f, "\nRound {round} of at most {}.", discussion.max_rounds)?;
        if !self.notes.is_empty() {
            writeln!(f, "\nThe user added:")?;
            for note in self.notes {
                writeln!(f, "- {note}")?;
            }
        }
        if let Some(before) = self.before {
            writeln!(f, "\nWhat everyone said in the last round:")?;
            for (name, text) in before {
                writeln!(f, "\n## {name}\n{text}")?;
            }
        }
        writeln!(
            f,
            "\nGive your own view in a few short paragraphs; weigh what the \
             others said."
        )?;
        if *round > 1 {
            writeln!(
                f,
                "If you keep your position and have nothing new to add, end \
                 your answer with the line {KEEP_MARK}."
            )?;
        }
        Ok(())
    }
}

/// What the chair is asked at the end of a cycle (§7.2 step 4).
struct SummaryPrompt<'a> {
    topic: &'a str,
    rounds: &'a [Vec<(String, String)>],
}

impl fmt::Display for SummaryPrompt<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "You chair a round-table discussion. Do not change files.\n\n\
             Topic: {}",
            self.topic
        )?;
        for (index, round) in self.rounds.iter().enumerate() {
            writeln!(f, "\n# Round {}", index + 1)?;
            for (name, text) in round {
                writeln!(f, "\n## {name}\n{text}")?;
            }
        }
        writeln!(
            f,
            "\nSum the discussion up for the user: where the members agree, \
             where they differ, and what you recommend."
        )
    }
}

/// What a speaker the user `@`-mentioned is asked (§7.2 step 6).
struct AskPrompt<'a> {
    topic: &'a str,
    speaker: &'a Speaker,
    text: &'a str,
}

impl fmt::Display for AskPrompt<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "You take part in a round-table discussion as \"{}\". Do not \
             change files.",
            self.speaker.name
        )?;
        let role = self.speaker.role.trim();
        if !role.is_empty() {
            writeln!(f, "Your role: {role}")?;
        }
        if !self.topic.is_empty() {
            writeln!(f, "\nTopic: {}", self.topic)?;
        }
        writeln!(
            f,
            "\nThe user asks you directly; answer briefly:\n{}",
            self.text
        )
    }
}

/// Whom `text` asks: every member for `@所有人` / `@everyone`, else the
/// speaker each `@` names, ignoring case; none for a new cycle. Where
/// several names fit one `@` (`Bo`, `Bob`), the longest counts.
fn addressed<'a>(text: &str, discussion: &'a Discussion) -> Vec<&'a Speaker> {
    let lowered = text.to_lowercase();
    let speakers: Vec<(&Speaker, String)> = discussion
        .members
        .iter()
        .chain(std::iter::once(&discussion.chair))
        .map(|s| (s, s.name.to_lowercase()))
        .collect();
    let mut asked: Vec<&Speaker> = Vec::new();
    // What follows each `@`, up to the next one.
    for rest in lowered.split('@').skip(1) {
        if EVERYONE.iter().any(|word| rest.starts_with(word)) {
            return discussion.members.iter().collect();
        }
        let named = speakers
            .iter()
            .filter(|(_, name)| rest.starts_with(name.as_str()))
            .max_by_key(|(_, name)| name.len());
        if let Some((speaker, _)) = named
            && !asked.iter().any(|a| a.id == speaker.id)
        {
            asked.push(speaker);
        }
    }
    asked
}

/// What an answer reads as in the discussion: its text without the keep
/// mark, or why there is none.
fn spoken(answer: Result<String, String>) -> String {
    match answer {
        Ok(text) => text.replace(KEEP_MARK, "").trim().to_owned(),
        Err(error) => format!("（没有回答：{error}）"),
    }
}

/// Whether every answer of a round keeps its position (§7.2 step 3).
fn all_kept(answers: &[Result<String, String>]) -> bool {
    answers.iter().all(|answer| {
        answer.as_ref().is_ok_and(|text| text.contains(KEEP_MARK))
    })
}

/// What a discussion does when a message comes in.
enum Work {
    /// A cycle on `topic`; `None` goes on with the topic set, taking up
    /// what the user said too late for the last cycle.
    Cycle { topic: Option<String> },
    /// Only `asked` answer `text`.
    Answer { asked: Vec<String>, text: String },
}

/// A discussion at work: what the user said meanwhile, and its task.
struct Running {
    notes: Vec<String>,
    task: Option<AbortHandle>,
}

/// Runs discussions: their cycles, answers and cancels.
pub(crate) struct Discussions {
    store: Store,
    events: broadcast::Sender<CoreEvent>,
    sessions: Arc<Sessions>,
    /// The discussions at work now.
    running: std::sync::Mutex<HashMap<ConversationId, Running>>,
}

impl Discussions {
    /// Discussions kept in `store`, told through `events`, their speakers
    /// run by `sessions`.
    pub(crate) fn new(
        store: Store,
        events: broadcast::Sender<CoreEvent>,
        sessions: Arc<Sessions>,
    ) -> Self {
        Self {
            store,
            events,
            sessions,
            running: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// The table of running discussions; a poisoned lock is taken as is,
    /// as its plain data stays whole.
    fn running(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<ConversationId, Running>> {
        self.running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `speaker` checked: a name, a role, and an agent Helm knows that
    /// can be kept read-only; an id given.
    fn speaker(mut speaker: Speaker) -> Result<Speaker, RpcError> {
        speaker.name =
            checked(&speaker.name, MAX_NAME, true, "a speaker's name")?;
        speaker.role = checked(&speaker.role, MAX_ROLE, false, "a role")?;
        let adapter = find_adapter(&speaker.agent_id).ok_or_else(|| {
            RpcError::refused(format!("unknown agent {}", speaker.agent_id))
        })?;
        if adapter.read_only_options().is_none() {
            return Err(RpcError::refused(format!(
                "{} cannot be kept read-only",
                adapter.name()
            )));
        }
        speaker.id = uuid::Uuid::new_v4().simple().to_string();
        speaker.conversation_id = None;
        Ok(speaker)
    }

    /// `discussion.create`: checked as §7.1 says, then the conversation
    /// and its discussion.
    pub(crate) async fn create(
        &self,
        new: NewDiscussion,
    ) -> Result<Conversation, RpcError> {
        if !(MIN_SPEAKERS..=MAX_SPEAKERS).contains(&new.members.len()) {
            return Err(RpcError::refused(format!(
                "a discussion has {MIN_SPEAKERS} to {MAX_SPEAKERS} members besides its chair"
            )));
        }
        if !(1..=MAX_ROUNDS).contains(&new.max_rounds) {
            return Err(RpcError::refused(format!(
                "a cycle has 1 to {MAX_ROUNDS} rounds"
            )));
        }
        let chair = Self::speaker(new.chair)?;
        let members = new
            .members
            .into_iter()
            .map(Self::speaker)
            .collect::<Result<Vec<_>, _>>()?;
        let mut names: Vec<String> = std::iter::once(&chair)
            .chain(&members)
            .map(|s| s.name.to_lowercase())
            .collect();
        names.sort();
        if names.windows(2).any(|pair| pair.first() == pair.last()) {
            return Err(RpcError::refused("two speakers share a name"));
        }
        let mut conversation = NewConversation::builder()
            .kind(ConversationKind::Discussion)
            .agent_id(chair.agent_id.clone())
            .title(new.title.trim())
            .build();
        conversation.project_id = new.project_id;
        let conversation = self.store.create_conversation(conversation).await?;
        let now = now_ms();
        let discussion = Discussion::builder()
            .conversation_id(conversation.id.clone())
            .members(members)
            .chair(chair)
            .max_rounds(new.max_rounds)
            .created_at(now)
            .updated_at(now)
            .build();
        // shortcut: not one transaction with the conversation; a failure
        // here leaves an empty discussion conversation the user can delete.
        self.store.save_discussion(&discussion).await?;
        tracing::info!(
            "created discussion {} with {} members",
            conversation.id,
            discussion.members.len()
        );
        Ok(conversation)
    }

    /// `discussion.get`.
    pub(crate) async fn get(
        &self,
        id: &ConversationId,
    ) -> Result<Discussion, RpcError> {
        self.store.discussion(id).await?.ok_or_else(|| {
            RpcError::new(RpcError::NOT_FOUND, format!("discussion {id}"))
        })
    }

    /// `chat.send` to a discussion (§7.2): kept as the user's message,
    /// then a note for the next round while it works, an answer of the
    /// speakers it `@`-mentions, or a new cycle. `None` for another kind
    /// of conversation.
    pub(crate) async fn send(
        self: &Arc<Self>,
        send: &SendMessage,
    ) -> Result<Option<TurnStarted>, RpcError> {
        let id = &send.conversation_id;
        let Some(discussion) = self.store.discussion(id).await? else {
            return Ok(None);
        };
        if !send.images.is_empty() {
            return Err(RpcError::refused("a discussion takes no images"));
        }
        let text = checked(&send.text, usize::MAX, true, "the message")?;
        self.sessions
            .note(
                id,
                ChatContent::UserMessage {
                    text: text.clone(),
                    images: Vec::new(),
                    fork_cursor: None,
                },
            )
            .await;
        let started = TurnStarted {
            turn_id: uuid::Uuid::new_v4().to_string(),
            queued_id: None,
        };
        let mut running = self.running();
        if let Some(at_work) = running.get_mut(id) {
            tracing::info!(
                "discussion {} notes the user's word for its next round",
                id
            );
            at_work.notes.push(text);
            return Ok(Some(started));
        }
        let asked: Vec<String> = addressed(&text, &discussion)
            .into_iter()
            .map(|speaker| speaker.id.clone())
            .collect();
        let work = if asked.is_empty() {
            Work::Cycle { topic: Some(text) }
        } else {
            Work::Answer { asked, text }
        };
        running.insert(
            id.clone(),
            Running {
                notes: Vec::new(),
                task: None,
            },
        );
        let this = Arc::clone(self);
        let owner = id.clone();
        let task = tokio::spawn(async move { this.work(owner, work).await });
        // The task waits on this lock before it can end and remove itself.
        if let Some(at_work) = running.get_mut(id) {
            at_work.task = Some(task.abort_handle());
        }
        Ok(Some(started))
    }

    /// `chat.cancel` of a discussion: its work stops and its speakers'
    /// turns end. Whether `id` was a discussion at work.
    pub(crate) async fn cancel(&self, id: &ConversationId) -> bool {
        let Some(at_work) = self.running().remove(id) else {
            return false;
        };
        tracing::info!("cancelling the work of discussion {}", id);
        if let Some(task) = at_work.task {
            task.abort();
        }
        if let Ok(Some(discussion)) = self.store.discussion(id).await {
            let speakers = discussion
                .members
                .iter()
                .chain(std::iter::once(&discussion.chair));
            for child in speakers.filter_map(|s| s.conversation_id.clone()) {
                if let Err(error) = self
                    .sessions
                    .cancel(CancelTurn {
                        conversation_id: child.clone(),
                    })
                    .await
                {
                    tracing::warn!(
                        "cancelling speaker {} failed: {}",
                        child,
                        error.message
                    );
                }
            }
        }
        self.sessions.set_status(id, ConversationStatus::Idle).await;
        true
    }

    /// Does `work` in discussion `id`, busy meanwhile; a failure is said
    /// in the discussion. What the user said after the last round came
    /// is taken up by one more cycle, so no word is left unheard.
    async fn work(self: Arc<Self>, id: ConversationId, mut work: Work) {
        self.sessions
            .set_status(&id, ConversationStatus::Running)
            .await;
        loop {
            let done = self.run(&id, work).await;
            if let Err(error) = &done {
                tracing::warn!("discussion {} stopped: {}", id, error);
                self.sessions
                    .note(
                        &id,
                        ChatContent::AgentMessage {
                            text: format!("讨论中断：{error}"),
                        },
                    )
                    .await;
            }
            {
                // Checked and removed under one lock: a word sent between
                // is either seen here or starts work of its own.
                let mut running = self.running();
                let late = running
                    .get(&id)
                    .is_some_and(|at_work| !at_work.notes.is_empty());
                if done.is_err() || !late {
                    running.remove(&id);
                    break;
                }
            }
            tracing::info!(
                "discussion {} takes up what came after its last round",
                id
            );
            work = Work::Cycle { topic: None };
        }
        self.sessions
            .set_status(&id, ConversationStatus::Idle)
            .await;
    }

    /// Takes what the user said to discussion `id` since it was last
    /// taken.
    fn take_notes(&self, id: &ConversationId) -> Vec<String> {
        self.running()
            .get_mut(id)
            .map(|at_work| std::mem::take(&mut at_work.notes))
            .unwrap_or_default()
    }

    /// Loads discussion `id`, seats its speakers and does `work` in it.
    async fn run(&self, id: &ConversationId, work: Work) -> Result<(), String> {
        let mut discussion = self
            .store
            .discussion(id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("the discussion is gone")?;
        match work {
            Work::Cycle { topic } => {
                // Late words before any topic become the topic.
                let topic = topic.or_else(|| {
                    discussion
                        .topic
                        .is_empty()
                        .then(|| self.take_notes(id).join("\n"))
                });
                let new_topic = topic.is_some();
                if let Some(topic) = topic {
                    discussion.topic = topic;
                }
                self.seat(&mut discussion, new_topic).await?;
                if new_topic {
                    self.name_after_topic(&discussion).await;
                }
                self.cycle(&discussion).await
            }
            Work::Answer { asked, text } => {
                self.seat(&mut discussion, false).await?;
                self.answer(&discussion, &asked, &text).await
            }
        }
    }

    /// Gives every speaker of `discussion` its child conversation, and
    /// keeps the discussion when that or `changed` changed it.
    async fn seat(
        &self,
        discussion: &mut Discussion,
        changed: bool,
    ) -> Result<(), String> {
        let parent = self
            .store
            .existing_conversation(&discussion.conversation_id)
            .await
            .map_err(|error| error.to_string())?;
        let mut seated = false;
        let speakers = discussion
            .members
            .iter_mut()
            .chain(std::iter::once(&mut discussion.chair));
        for speaker in speakers.filter(|s| s.conversation_id.is_none()) {
            let mut new = NewConversation::builder()
                .kind(ConversationKind::Chat)
                .agent_id(speaker.agent_id.clone())
                .parent_id(parent.id.clone())
                .title(speaker.name.clone())
                .options(locked_options(
                    speaker.options.clone(),
                    &speaker.agent_id,
                    true,
                ))
                .build();
            new.project_id = parent.project_id.clone();
            let child = self
                .store
                .create_conversation(new)
                .await
                .map_err(|error| error.to_string())?;
            tracing::info!(
                "{} speaks in {} of {}",
                speaker.name,
                child.id,
                parent.id
            );
            speaker.conversation_id = Some(child.id);
            seated = true;
        }
        if seated || changed {
            *discussion = self
                .store
                .save_discussion(discussion)
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    /// Names an untitled discussion after the first line of its topic.
    async fn name_after_topic(&self, discussion: &Discussion) {
        let id = &discussion.conversation_id;
        let title: String = discussion
            .topic
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(60)
            .collect();
        if self
            .store
            .name_conversation(id, &title)
            .await
            .unwrap_or(false)
            && let Ok(Some(named)) = self.store.conversation(id).await
        {
            let _ = self.events.send(CoreEvent::ConversationChanged(named));
        }
    }

    /// Records `text` as what `speaker` said in `discussion`: in `round`
    /// of a cycle, or the chair's `summary`.
    async fn say(
        &self,
        discussion: &Discussion,
        speaker: &Speaker,
        round: Option<u32>,
        text: String,
        summary: bool,
    ) {
        let speech = Speech::builder()
            .speaker_id(speaker.id.clone())
            .name(speaker.name.clone())
            .round(round)
            .text(text)
            .summary(summary)
            .build();
        self.sessions
            .note(&discussion.conversation_id, ChatContent::Speech(speech))
            .await;
    }

    /// One cycle on the topic of `discussion` (§7.2 steps 1-4): rounds
    /// until everyone keeps their position or the rounds run out, then
    /// the chair's summary.
    async fn cycle(&self, discussion: &Discussion) -> Result<(), String> {
        let id = &discussion.conversation_id;
        let mut rounds: Vec<Vec<(String, String)>> = Vec::new();
        for round in 1..=discussion.max_rounds {
            let notes = self.take_notes(id);
            let prompts: Vec<String> = discussion
                .members
                .iter()
                .map(|speaker| {
                    RoundPrompt {
                        discussion,
                        speaker,
                        round,
                        notes: &notes,
                        before: rounds.last().map(Vec::as_slice),
                    }
                    .to_string()
                })
                .collect();
            tracing::info!("discussion {} starts round {}", id, round);
            let answers = futures::future::join_all(
                discussion
                    .members
                    .iter()
                    .zip(prompts)
                    .map(|(speaker, prompt)| self.speak(speaker, prompt)),
            )
            .await;
            let kept = round > 1 && all_kept(&answers);
            let mut said = Vec::with_capacity(answers.len());
            for (speaker, answer) in discussion.members.iter().zip(answers) {
                let text = spoken(answer);
                self.say(discussion, speaker, Some(round), text.clone(), false)
                    .await;
                said.push((speaker.name.clone(), text));
            }
            rounds.push(said);
            if kept {
                tracing::info!(
                    "discussion {} ends early after round {}",
                    id,
                    round
                );
                break;
            }
        }
        let chair = &discussion.chair;
        let summary = SummaryPrompt {
            topic: &discussion.topic,
            rounds: &rounds,
        };
        let summary = self.speak(chair, summary.to_string()).await?;
        self.say(discussion, chair, None, summary, true).await;
        tracing::info!(
            "discussion {} finished a cycle in {} rounds",
            id,
            rounds.len()
        );
        Ok(())
    }

    /// The speakers `asked` answer `text`, together (§7.2 step 6).
    async fn answer(
        &self,
        discussion: &Discussion,
        asked: &[String],
        text: &str,
    ) -> Result<(), String> {
        let speakers: Vec<&Speaker> = discussion
            .members
            .iter()
            .chain(std::iter::once(&discussion.chair))
            .filter(|s| asked.contains(&s.id))
            .collect();
        let answers =
            futures::future::join_all(speakers.iter().map(|speaker| {
                let prompt = AskPrompt {
                    topic: &discussion.topic,
                    speaker,
                    text,
                }
                .to_string();
                self.speak(speaker, prompt)
            }))
            .await;
        for (speaker, answer) in speakers.into_iter().zip(answers) {
            self.say(discussion, speaker, None, spoken(answer), false)
                .await;
        }
        Ok(())
    }

    /// Sends `prompt` to `speaker`'s conversation and waits for its turn
    /// to end; what it answered in that turn.
    async fn speak(
        &self,
        speaker: &Speaker,
        prompt: String,
    ) -> Result<String, String> {
        let child = speaker
            .conversation_id
            .clone()
            .ok_or("the speaker has no conversation")?;
        // Subscribed before sending, so the turn's end cannot pass unseen.
        let mut events = self.events.subscribe();
        let before = self
            .store
            .chat_items_before(&child, i64::MAX, 1)
            .await
            .map_err(|e| e.to_string())?
            .first()
            .map_or(0, |item| item.seq);
        self.sessions
            .send(
                SendMessage::builder()
                    .conversation_id(child.clone())
                    .text(prompt)
                    .build(),
            )
            .await
            .map_err(|error| error.message)?;
        self.turn_end(&mut events, &child).await?;
        let items: Vec<ChatItem> = self
            .store
            .chat_items_after(&child, before, 1000)
            .await
            .map_err(|e| e.to_string())?;
        // An agent may split its answer into several messages.
        let said: Vec<String> = items
            .iter()
            .filter_map(|item| match ChatContent::try_from(item) {
                Ok(ChatContent::AgentMessage { text }) => Some(text),
                _ => None,
            })
            .collect();
        if said.is_empty() {
            return Err("no answer".to_owned());
        }
        Ok(said.join("\n\n"))
    }

    /// Waits until `child`'s turn ends: its turn-end item, or, when events
    /// were missed or none came for a while, its status no longer busy.
    async fn turn_end(
        &self,
        events: &mut broadcast::Receiver<CoreEvent>,
        child: &ConversationId,
    ) -> Result<(), String> {
        loop {
            match tokio::time::timeout(TURN_CHECK, events.recv()).await {
                Ok(Ok(CoreEvent::ChatItem(item)))
                    if item.conversation_id == *child
                        && item.kind == "turn_end" =>
                {
                    return Ok(());
                }
                Ok(Ok(_)) => {}
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    return Err("Helm is stopping".to_owned());
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) | Err(_) => {
                    let busy = self
                        .store
                        .conversation(child)
                        .await
                        .map_err(|e| e.to_string())?
                        .is_some_and(|c| c.status.is_busy());
                    if !busy {
                        return Ok(());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use helm_protocol::discussion::{Discussion, KEEP_MARK, Speaker};
    use helm_protocol::model::ConversationId;

    use super::{addressed, all_kept, spoken};

    /// A speaker called `name`.
    fn speaker(name: &str) -> Speaker {
        Speaker {
            id: name.to_lowercase(),
            name: name.to_owned(),
            agent_id: "codex-acp".to_owned(),
            options: serde_json::json!({}),
            role: String::new(),
            conversation_id: None,
        }
    }

    #[test]
    fn a_mention_asks_only_whom_it_names() {
        let discussion = Discussion::builder()
            .conversation_id(ConversationId("d".into()))
            .members(vec![speaker("Ann"), speaker("Bo"), speaker("Bob")])
            .chair(speaker("Chair"))
            .max_rounds(3)
            .created_at(0)
            .updated_at(0)
            .build();
        let ids = |text: &str| -> Vec<String> {
            addressed(text, &discussion)
                .into_iter()
                .map(|s| s.id.clone())
                .collect()
        };
        assert!(ids("What now?").is_empty(), "no mention starts a cycle");
        assert_eq!(ids("@ann what do you say?"), ["ann"]);
        assert_eq!(ids("@Bo and @Chair?"), ["bo", "chair"]);
        assert_eq!(ids("@所有人 one line each"), ["ann", "bo", "bob"]);
        assert_eq!(ids("@Everyone, one line each"), ["ann", "bo", "bob"]);
        // The longest name that fits wins, so `@Bob` is not `@Bo`.
        assert_eq!(ids("@Bob?"), ["bob"]);
        assert_eq!(ids("@Bo，你呢？@bo"), ["bo"]);
        assert_eq!(ids("@主持人"), Vec::<String>::new());
    }

    #[test]
    fn a_round_ends_the_cycle_only_when_everyone_keeps() {
        let kept = format!("Same as before.\n{KEEP_MARK}");
        assert!(all_kept(&[Ok(kept.clone()), Ok(kept.clone())]));
        assert!(!all_kept(&[Ok(kept.clone()), Ok("New point.".into())]));
        assert!(!all_kept(&[Ok(kept.clone()), Err("no answer".into())]));
    }

    #[test]
    fn an_answer_reads_without_its_keep_mark() {
        assert_eq!(spoken(Ok(format!("Same.\n{KEEP_MARK}\n"))), "Same.");
        assert_eq!(spoken(Err("no answer".into())), "（没有回答：no answer）");
    }
}
