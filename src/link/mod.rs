//! A structured connection to an agent, behind its real screen.
//!
//! mmux used to know an agent only through its terminal: it typed prompts in and read
//! "working", "asking" and "done" back off the screen. A [`Link`] is the second
//! channel — the tool's own protocol — that answers those questions exactly:
//!
//! - **Codex** runs against a private `codex app-server`; mmux is a second JSON-RPC
//!   client on the same socket ([`codex`]).
//! - **Claude Code** and **Grok** report through hooks that call `mmux hook`
//!   ([`hooks`]); their prompts are still typed, and confirmed by a hook.
//!
//! One interface covers both shapes: [`Adapter`] (send, steer, interrupt, answer) plus
//! the state a `Link` folds out of the adapter's [`Event`]s (turn, question, reply,
//! background work). An adapter that can't do something over its protocol returns an
//! [`Act`] for the caller to perform on the pane instead — type this, press that — so
//! the session code never asks which tool it is talking to.
//!
//! A link is part of one launch: [`open`] makes it as the pane spawns, and dropping it
//! (a restart, a close, a quit) tears the connection down. A session without one — any
//! other tool, `control: direct: false` — keeps the screen heuristics. A link that
//! breaks says so ([`Phase::Broken`]) and stays broken; mmux does not quietly go back
//! to guessing from the screen.

pub mod codex;
pub mod hooks;
pub mod ws;

use crate::agent::Tool;
use crate::background::Background;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

/// How long a sent prompt may go unconfirmed before its delivery is called that.
const CONFIRM_WAIT: Duration = Duration::from_secs(20);

/// Where the connection itself stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Not heard from yet: the tool is booting (or sitting on a start-up dialog).
    /// Until it is [`Ready`](Phase::Ready) the screen is still read.
    Connecting,
    Ready,
    /// Lost, with why. Terminal for this launch — a restart opens a new link.
    Broken(String),
}

/// Something the agent is blocked on, with the options it really offers.
#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    /// The adapter's handle for it (a JSON-RPC request id, a hook's wait id).
    pub id: String,
    pub text: String,
    /// What it is about — the command to run, the files to edit.
    pub detail: Option<String>,
    pub options: Vec<String>,
    /// Whether free text is an answer too.
    pub free_text: bool,
    /// Whether it is the turn's own last word, and so stays open past the turn's
    /// end (Codex asking in its final message). Any other dies with its turn.
    pub lasting: bool,
    pub since: Instant,
}

/// What became of a prompt handed to [`Link::send`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// Handed over, not confirmed yet.
    Pending,
    /// The agent took it: a turn is running on it (or it joined the running one).
    Accepted,
    /// Typed while a turn was running; the tool holds it until that turn ends.
    Queued,
    Failed(String),
    /// Typed, but the tool never confirmed it (a slash command, a dialog in the way).
    Unconfirmed,
}

/// What an adapter reports. Folded into the [`Link`] by [`Link::pump`].
#[derive(Debug, PartialEq)]
pub enum Event {
    /// The connection is up; with the conversation id when the protocol names one.
    Ready(Option<String>),
    Broken(String),
    /// A turn began. `prompt` is the text that started it, when the tool says.
    Started {
        prompt: Option<String>,
    },
    /// A turn is presumed to follow the one that just ended — a prompt was queued
    /// behind it — though the tool hasn't said so. Running, but nothing confirmed.
    Held,
    /// The turn ended: its final reply, and why if it did not complete.
    Ended {
        reply: Option<String>,
        failure: Option<String>,
    },
    /// Background work that outlives the turn and will wake the agent.
    Background(Option<Background>),
    Asked(Question),
    /// The question with this id is settled (`None`: whatever was open).
    Settled(Option<String>),
    /// The protocol's own verdict on send number `seq`.
    Delivered(u64, Result<(), String>),
}

/// What the caller must do on the pane for an adapter that can't do it in-protocol.
#[derive(Debug, PartialEq, Eq)]
pub enum Act {
    /// Nothing: the protocol carried it.
    Done,
    /// Paste this text and press Enter.
    Type(String),
    /// Press this named key (`Escape`).
    Key(&'static str),
}

/// One tool's side of the interface. State lives in the [`Link`]; an adapter only
/// moves messages.
pub trait Adapter {
    /// What this connection is, for people: `codex app-server`, `claude hooks`.
    fn via(&self) -> &'static str;
    /// Drain whatever arrived since the last call. Never blocks.
    fn poll(&mut self) -> Vec<Event>;
    /// Hand over a prompt. `seq` tags the [`Event::Delivered`] that may follow.
    fn send(&mut self, seq: u64, text: &str) -> Result<Act, String>;
    /// Add to the turn that is running.
    fn steer(&mut self, seq: u64, text: &str) -> Result<Act, String>;
    /// Stop the turn that is running.
    fn interrupt(&mut self) -> Result<Act, String>;
    /// Answer `question` with option number `pick` (0-based) or with `text`.
    fn answer(
        &mut self,
        question: &Question,
        pick: Option<usize>,
        text: &str,
    ) -> Result<Act, String>;
    /// Whether questions reach this adapter as data, so the screen needn't be read
    /// for them once the link is ready.
    fn carries_questions(&self) -> bool;
    /// Whether background work that outlives a turn is reported, so the screen
    /// needn't be read for it.
    fn carries_background(&self) -> bool {
        false
    }
    /// Whether events arrive by the tool's hooks calling in (see
    /// [`Link::hears_through_hooks`]).
    fn hears_through_hooks(&self) -> bool {
        false
    }
    /// A hook call for this session (hook-fed adapters only): the event's payload in,
    /// what the hook process should do next out.
    fn hook(&mut self, _event: &Value) -> Value {
        Value::Null
    }
    /// Whether nothing has been heard from a hook-fed connection yet.
    fn silent(&self) -> bool {
        false
    }
}

/// What a launch needs from its link: how to start the tool so it is connected.
pub struct Opened {
    pub link: Link,
    /// A command to run *in front of* the tool's own (`sh -c … codex …`).
    pub wrap: Vec<String>,
    /// Extra arguments, placed right after the recipe's.
    pub args: Vec<String>,
    /// Extra environment for the pane.
    pub env: BTreeMap<String, String>,
}

/// What the launcher knows about the pane being started.
pub struct Launch<'a> {
    pub cmd: &'a str,
    pub cwd: &'a Path,
    /// The pane's full environment (mmux's identity variables plus the recipe's).
    pub env: &'a BTreeMap<String, String>,
    /// The session's `s<N>` handle.
    pub handle: &'a str,
    /// mmux's note for the agent's system prompt, if it gets one.
    pub note: Option<&'a str>,
    /// The conversation a resume is about to reopen.
    pub resume: Option<&'a str>,
}

/// Open the link for a launch of `tool`, or say why there is none. `Ok(None)`: this
/// tool has no adapter.
pub fn open(tool: Tool, launch: &Launch) -> Result<Option<Opened>, String> {
    let (adapter, wrap, args, env): (Box<dyn Adapter>, _, _, _) = match tool {
        Tool::Codex => {
            let (a, wrap, args) = codex::open(launch)?;
            (Box::new(a), wrap, args, BTreeMap::new())
        }
        Tool::Claude | Tool::Grok => {
            let Some((a, args, env)) = hooks::open(tool, launch)? else {
                return Ok(None);
            };
            (Box::new(a), Vec::new(), args, env)
        }
        Tool::Pi => return Ok(None),
    };
    Ok(Some(Opened {
        link: Link::new(adapter),
        wrap,
        args,
        env,
    }))
}

/// A session's structured connection and the state read from it.
pub struct Link {
    adapter: Box<dyn Adapter>,
    phase: Phase,
    /// A turn is running.
    running: bool,
    question: Option<Question>,
    reply: Option<String>,
    /// Why the last turn didn't complete, until the next one starts.
    failure: Option<String>,
    background: Option<Background>,
    /// The conversation id the protocol reported.
    conversation: Option<String>,
    /// The last send: its number, its text, when, and what became of it.
    sent: Option<(u64, String, Instant, Delivery)>,
    seq: u64,
    /// A turn ended since [`take_finished`](Self::take_finished) was last asked.
    finished: bool,
}

/// What [`Link::pump`] saw happen, for the session to act on.
#[derive(Default)]
pub struct Pumped {
    /// A question appeared.
    pub asked: bool,
    /// The connection broke just now.
    pub broke: Option<String>,
    /// It never came up, and by now it should have: why, for the row.
    pub quiet: Option<String>,
}

impl Link {
    pub fn new(adapter: Box<dyn Adapter>) -> Link {
        Link {
            adapter,
            phase: Phase::Connecting,
            running: false,
            question: None,
            reply: None,
            failure: None,
            background: None,
            conversation: None,
            sent: None,
            seq: 0,
            finished: false,
        }
    }

    /// Fold in whatever the adapter has heard. `held`: a start-up dialog is on the
    /// screen, which excuses a silent link. Called every tick.
    pub fn pump(&mut self, held: bool) -> Pumped {
        let mut out = Pumped::default();
        for event in self.adapter.poll() {
            if matches!(self.phase, Phase::Broken(_)) {
                break;
            }
            match event {
                Event::Ready(conversation) => {
                    self.phase = Phase::Ready;
                    if conversation.is_some() {
                        self.conversation = conversation;
                    }
                }
                Event::Broken(why) => {
                    out.broke = Some(why.clone());
                    self.phase = Phase::Broken(why);
                    self.running = false;
                    self.question = None;
                }
                Event::Started { prompt } => {
                    self.phase = Phase::Ready;
                    // A new turn leaves the last one's question behind; a prompt
                    // added to a running turn does not answer what that turn asks.
                    if !self.running {
                        self.question = None;
                    }
                    self.running = true;
                    self.failure = None;
                    // The last reply belongs to a turn that is now history.
                    self.reply = None;
                    self.confirm(prompt.as_deref());
                }
                Event::Held => {
                    self.running = true;
                    self.reply = None;
                }
                Event::Ended { reply, failure } => {
                    self.phase = Phase::Ready;
                    self.running = false;
                    self.finished = true;
                    if reply.is_some() {
                        self.reply = reply;
                    }
                    self.failure = failure;
                    // An approval dies with its turn; a question that *is* the
                    // turn's last word (Codex in plan mode) stays open.
                    if self.question.as_ref().is_some_and(|q| !q.lasting) {
                        self.question = None;
                    }
                }
                Event::Background(bg) => self.background = bg,
                Event::Asked(q) => {
                    out.asked = true;
                    self.question = Some(q);
                }
                Event::Settled(id) => {
                    // An adapter may extend a request's id for one of its questions
                    // (`req:7:color`): the request settling settles it.
                    let same = |q: &Question, id: &str| {
                        q.id == id
                            || q.id
                                .strip_prefix(id)
                                .is_some_and(|rest| rest.starts_with(':'))
                    };
                    if id
                        .as_deref()
                        .is_none_or(|id| self.question.as_ref().is_some_and(|q| same(q, id)))
                    {
                        self.question = None;
                    }
                }
                Event::Delivered(seq, result) => {
                    if let Some(sent) = self.sent.as_mut().filter(|s| s.0 == seq) {
                        sent.3 = match result {
                            Ok(()) => Delivery::Accepted,
                            Err(e) => Delivery::Failed(e),
                        };
                    }
                }
            }
        }
        if held {
            self.hold();
        }
        let mut gave_up = false;
        if let Some(sent) = self.sent.as_mut() {
            let waiting = matches!(sent.3, Delivery::Pending)
                || (matches!(sent.3, Delivery::Queued) && !self.running);
            if waiting && sent.2.elapsed() >= CONFIRM_WAIT {
                sent.3 = Delivery::Unconfirmed;
                gave_up = true;
            }
        }
        // A prompt went in and the tool never said a word. Its hooks may be switched
        // off — or it sits at a start-up dialog mmux can't read, and they will fire
        // once that is answered. Not broken, then, but not to be kept quiet either.
        if gave_up && self.phase == Phase::Connecting && self.adapter.silent() {
            out.quiet = Some(format!(
                "no {} events yet, though a prompt was sent — a start-up dialog on its screen, or hooks disabled in its settings",
                self.adapter.via()
            ));
        }
        out
    }

    /// A turn started: the pending send it confirms, if its text fits. A queued send
    /// only counts once the turn it waited behind has ended.
    fn confirm(&mut self, prompt: Option<&str>) {
        let Some(sent) = self.sent.as_mut() else {
            return;
        };
        // A turn starting after a prompt was given up on shows the tool does report:
        // whatever started it, the agent has taken its input.
        if matches!(sent.3, Delivery::Unconfirmed) {
            sent.3 = Delivery::Accepted;
        }
        if !matches!(sent.3, Delivery::Pending | Delivery::Queued) {
            return;
        }
        if prompt.is_none_or(|p| same_prompt(p, &sent.1)) {
            sent.3 = Delivery::Accepted;
        }
    }

    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    pub fn ready(&self) -> bool {
        self.phase == Phase::Ready
    }

    pub fn via(&self) -> &'static str {
        self.adapter.via()
    }

    /// A turn is running (state).
    pub fn running(&self) -> bool {
        self.running
    }

    pub fn question(&self) -> Option<&Question> {
        self.question.as_ref()
    }

    /// The last turn's final reply.
    pub fn reply(&self) -> Option<&str> {
        self.reply.as_deref()
    }

    pub fn background(&self) -> Option<Background> {
        self.background
    }

    pub fn conversation(&self) -> Option<&str> {
        self.conversation.as_deref()
    }

    pub fn carries_questions(&self) -> bool {
        self.adapter.carries_questions()
    }

    pub fn carries_background(&self) -> bool {
        self.adapter.carries_background()
    }

    /// Whether events reach this link by the tool's hooks calling in — a path that
    /// can go quiet without anything closing.
    pub fn hears_through_hooks(&self) -> bool {
        self.adapter.hears_through_hooks()
    }

    /// Declare the connection lost, from outside: see [`Phase::Broken`].
    pub fn fail(&mut self, why: &str) {
        self.phase = Phase::Broken(why.to_string());
        self.running = false;
        self.question = None;
    }

    /// Whether a turn ended since this was last asked — once per turn, for the
    /// "finished" notification.
    pub fn take_finished(&mut self) -> bool {
        std::mem::take(&mut self.finished)
    }

    /// Note a prompt that reaches the agent outside [`send`](Self::send) — its launch
    /// argument — so a waiter holds until the turn on it has started.
    pub fn expect(&mut self, text: &str) {
        self.seq += 1;
        self.sent = Some((
            self.seq,
            text.to_string(),
            Instant::now(),
            Delivery::Pending,
        ));
    }

    /// The prompt on its way in can't have arrived yet (a start-up dialog is up, mmux
    /// is still holding the typing back): don't count that time against it.
    pub fn hold(&mut self) {
        if let Some(sent) = self.sent.as_mut() {
            if matches!(sent.3, Delivery::Pending) {
                sent.2 = Instant::now();
            }
        }
    }

    /// A broken link refuses everything; one still connecting leaves it to the
    /// adapter, which knows whether it can act yet (typing works before any hook fired).
    fn usable(&self) -> Result<(), String> {
        match &self.phase {
            Phase::Ready | Phase::Connecting => Ok(()),
            Phase::Broken(why) => Err(format!(
                "its {} connection is lost ({why}) — restart the agent to reconnect",
                self.via()
            )),
        }
    }

    /// Hand the agent a prompt. The delivery starts [`Delivery::Pending`] (or
    /// [`Delivery::Queued`] behind a running turn the tool won't add it to) and
    /// settles as events arrive.
    pub fn send(&mut self, text: &str) -> Result<Act, String> {
        self.usable()?;
        // A slash or shell command is the TUI's own to run, not a prompt: typed, and
        // with no turn to expect from it.
        if text.trim_start().starts_with(['/', '!']) {
            self.sent = None;
            return Ok(Act::Type(text.to_string()));
        }
        self.seq += 1;
        let act = self.adapter.send(self.seq, text)?;
        // Typed into a busy TUI, a prompt waits its turn; one the protocol takes is
        // answered for by the protocol.
        let state = match (&act, self.running) {
            (Act::Type(_), true) => Delivery::Queued,
            _ => Delivery::Pending,
        };
        self.sent = Some((self.seq, text.to_string(), Instant::now(), state));
        Ok(act)
    }

    /// Add `text` to the running turn.
    pub fn steer(&mut self, text: &str) -> Result<Act, String> {
        self.usable()?;
        if !self.running {
            return Err("no turn is running — use `mmux send`".into());
        }
        self.seq += 1;
        let act = self.adapter.steer(self.seq, text)?;
        let state = match act {
            Act::Done => Delivery::Pending,
            // Typed mid-turn: the tool decides whether it lands now or after.
            _ => Delivery::Queued,
        };
        self.sent = Some((self.seq, text.to_string(), Instant::now(), state));
        Ok(act)
    }

    pub fn interrupt(&mut self) -> Result<Act, String> {
        self.usable()?;
        if !self.running {
            return Err("no turn is running".into());
        }
        self.adapter.interrupt()
    }

    /// Answer the open question: `pick` indexes its options, else `text` is the answer.
    pub fn answer(&mut self, pick: Option<usize>, text: &str) -> Result<Act, String> {
        self.usable()?;
        let question = self.question.clone().ok_or("nothing is being asked")?;
        let act = self.adapter.answer(&question, pick, text)?;
        // Answered: a second answer before the tool's own word on it arrives must
        // find nothing open, not send a second reply.
        self.question = None;
        Ok(act)
    }

    /// The prompt on its way in was not submitted after all.
    pub fn reject(&mut self, why: &str) {
        if let Some(sent) = self.sent.as_mut() {
            if matches!(sent.3, Delivery::Pending | Delivery::Queued) {
                sent.3 = Delivery::Failed(why.to_string());
            }
        }
    }

    /// Pass a hook call to the adapter.
    pub fn hook(&mut self, event: &Value) -> Value {
        self.adapter.hook(event)
    }
}

/// Whether the prompt a tool reports (`got`) is the one mmux sent. A prompt that
/// can't be matched is still confirmed by the turn it starts, only later — see
/// [`Link::confirm`]'s callers. Tools trim and
/// re-wrap what is pasted, so compare the words, and only a leading stretch of them.
fn same_prompt(got: &str, sent: &str) -> bool {
    let words = |s: &str| {
        // Claude reports a pasted multi-line prompt inside `<pasted_content id="…">`
        // lines of its own.
        s.lines()
            .filter(|l| {
                !l.trim_start().starts_with("<pasted_content") && l.trim() != "</pasted_content>"
            })
            .flat_map(str::split_whitespace)
            .take(40)
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let (got, sent) = (words(got), words(sent));
    !got.is_empty() && (got.contains(&sent) || sent.contains(&got))
}

/// A link as `mmux status`/`ls` report it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LinkInfo {
    /// `codex app-server` | `claude hooks` | `grok hooks`.
    pub via: String,
    /// `connecting` | `ready` | `broken`.
    pub state: String,
    /// Why it broke.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// A turn is running.
    #[serde(default)]
    pub turn: bool,
    /// Why the last turn did not complete (`interrupted`, an API error).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_failure: Option<String>,
    /// The last `send`/`steer`: its number and what became of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<DeliveryInfo>,
}

/// What became of a sent prompt.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct DeliveryInfo {
    pub seq: u64,
    /// `pending` | `accepted` | `queued` | `failed` | `unconfirmed`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Link {
    pub fn info(&self) -> LinkInfo {
        let (state, error) = match &self.phase {
            Phase::Connecting => ("connecting", None),
            Phase::Ready => ("ready", None),
            Phase::Broken(why) => ("broken", Some(why.clone())),
        };
        LinkInfo {
            via: self.via().to_string(),
            state: state.to_string(),
            error,
            turn: self.running,
            turn_failure: self.failure.clone(),
            delivery: self.sent.as_ref().map(|(seq, _, _, d)| {
                let (state, error) = match d {
                    Delivery::Pending => ("pending", None),
                    Delivery::Accepted => ("accepted", None),
                    Delivery::Queued => ("queued", None),
                    Delivery::Failed(e) => ("failed", Some(e.clone())),
                    Delivery::Unconfirmed => ("unconfirmed", None),
                };
                DeliveryInfo {
                    seq: *seq,
                    state: state.to_string(),
                    error,
                }
            }),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    impl Link {
        fn delivery(&self) -> Option<(u64, &Delivery)> {
            self.sent.as_ref().map(|s| (s.0, &s.3))
        }

        fn failure(&self) -> Option<&str> {
            self.failure.as_deref()
        }
    }
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A scripted adapter: events are queued by the test, calls are recorded.
    #[derive(Default)]
    pub(crate) struct Fake {
        pub events: Rc<RefCell<Vec<Event>>>,
        pub typed: bool,
    }

    impl Adapter for Fake {
        fn via(&self) -> &'static str {
            "fake"
        }
        fn poll(&mut self) -> Vec<Event> {
            self.events.borrow_mut().drain(..).collect()
        }
        fn send(&mut self, _seq: u64, text: &str) -> Result<Act, String> {
            Ok(match self.typed {
                true => Act::Type(text.to_string()),
                false => Act::Done,
            })
        }
        fn steer(&mut self, seq: u64, text: &str) -> Result<Act, String> {
            self.send(seq, text)
        }
        fn interrupt(&mut self) -> Result<Act, String> {
            Ok(Act::Key("Escape"))
        }
        fn answer(&mut self, _: &Question, _: Option<usize>, _: &str) -> Result<Act, String> {
            Ok(Act::Done)
        }
        fn carries_questions(&self) -> bool {
            true
        }
        fn silent(&self) -> bool {
            true
        }
    }

    pub(crate) fn fake(typed: bool) -> (Link, Rc<RefCell<Vec<Event>>>) {
        let events = Rc::new(RefCell::new(Vec::new()));
        let link = Link::new(Box::new(Fake {
            events: events.clone(),
            typed,
        }));
        (link, events)
    }

    fn question(free_text: bool) -> Question {
        Question {
            id: "q1".into(),
            text: "Run it?".into(),
            detail: None,
            options: vec!["Yes".into(), "No".into()],
            free_text,
            lasting: false,
            since: Instant::now(),
        }
    }

    #[test]
    fn a_turn_runs_from_started_to_ended_and_keeps_its_reply() {
        let (mut link, events) = fake(false);
        events.borrow_mut().push(Event::Ready(Some("c1".into())));
        link.pump(false);
        assert!(link.ready() && !link.running());
        assert_eq!(link.conversation(), Some("c1"));

        assert_eq!(link.send("hi"), Ok(Act::Done));
        assert_eq!(link.delivery(), Some((1, &Delivery::Pending)));
        events
            .borrow_mut()
            .extend([Event::Delivered(1, Ok(())), Event::Started { prompt: None }]);
        link.pump(false);
        assert!(link.running());
        assert_eq!(link.delivery(), Some((1, &Delivery::Accepted)));

        events.borrow_mut().push(Event::Ended {
            reply: Some("done".into()),
            failure: None,
        });
        link.pump(false);
        assert!(!link.running());
        assert_eq!(link.reply(), Some("done"));
        assert!(link.take_finished());
        assert!(!link.take_finished(), "once per turn");
        assert!(
            link.steer("more").is_err(),
            "nothing to steer once it ended"
        );
    }

    #[test]
    fn a_presumed_start_confirms_no_queued_prompt() {
        let (mut link, events) = fake(true);
        events
            .borrow_mut()
            .extend([Event::Ready(None), Event::Started { prompt: None }]);
        link.pump(false);
        assert_eq!(link.send("next"), Ok(Act::Type("next".into())));
        assert_eq!(link.delivery(), Some((1, &Delivery::Queued)));
        events.borrow_mut().extend([
            Event::Ended {
                reply: Some("old".into()),
                failure: None,
            },
            Event::Held,
        ]);
        link.pump(false);
        assert!(link.running());
        assert_eq!(link.delivery(), Some((1, &Delivery::Queued)));
        assert_eq!(link.reply(), None, "not the turn before's");
        // Refused before its Enter: failed, whatever it was waiting for.
        link.reject("a question came up");
        assert!(matches!(link.delivery(), Some((1, Delivery::Failed(_)))));
    }

    #[test]
    fn a_question_is_answered_once_and_settles_with_its_request() {
        let (mut link, events) = fake(false);
        let mut q = question(true);
        q.id = "req:7:color".into();
        events.borrow_mut().extend([
            Event::Ready(None),
            Event::Started { prompt: None },
            Event::Asked(q.clone()),
        ]);
        link.pump(false);
        // A prompt added to the running turn doesn't answer what it asks.
        events.borrow_mut().push(Event::Started { prompt: None });
        link.pump(false);
        assert!(link.question().is_some());
        // Another request settling is not this one; its own is, id suffix or not.
        events
            .borrow_mut()
            .push(Event::Settled(Some("req:70".into())));
        link.pump(false);
        assert!(link.question().is_some());
        events
            .borrow_mut()
            .push(Event::Settled(Some("req:7".into())));
        link.pump(false);
        assert!(link.question().is_none());

        // Words are an answer to it, but it isn't the turn's last word: it ends with it.
        events.borrow_mut().push(Event::Asked(q.clone()));
        link.pump(false);
        events.borrow_mut().push(Event::Ended {
            reply: None,
            failure: None,
        });
        link.pump(false);
        assert!(link.question().is_none());

        // Answered once: a second answer finds nothing open.
        events.borrow_mut().push(Event::Asked(q));
        link.pump(false);
        assert!(link.answer(Some(0), "").is_ok());
        assert!(link.answer(Some(0), "").is_err());
    }

    #[test]
    fn a_typed_prompt_is_confirmed_by_its_own_text_and_queues_behind_a_turn() {
        let (mut link, events) = fake(true);
        events.borrow_mut().push(Event::Ready(None));
        link.pump(false);
        assert_eq!(
            link.send("fix the  parser"),
            Ok(Act::Type("fix the  parser".into()))
        );
        // A turn some other prompt started is not this one's confirmation.
        events.borrow_mut().push(Event::Started {
            prompt: Some("something the user typed".into()),
        });
        link.pump(false);
        assert_eq!(link.delivery(), Some((1, &Delivery::Pending)));
        events.borrow_mut().push(Event::Started {
            prompt: Some("Fix the parser".into()),
        });
        link.pump(false);
        assert_eq!(link.delivery(), Some((1, &Delivery::Accepted)));

        // Typed while that turn runs, the next one waits behind it.
        assert!(matches!(link.send("and the lexer"), Ok(Act::Type(_))));
        assert_eq!(link.delivery(), Some((2, &Delivery::Queued)));
        events.borrow_mut().extend([
            Event::Ended {
                reply: None,
                failure: None,
            },
            Event::Started {
                prompt: Some("and the lexer".into()),
            },
        ]);
        link.pump(false);
        assert_eq!(link.delivery(), Some((2, &Delivery::Accepted)));
    }

    #[test]
    fn a_failed_delivery_and_a_broken_link_say_so() {
        let (mut link, events) = fake(false);
        events.borrow_mut().push(Event::Ready(None));
        link.pump(false);
        link.send("hi").unwrap();
        events
            .borrow_mut()
            .push(Event::Delivered(1, Err("no thread".into())));
        link.pump(false);
        assert_eq!(
            link.delivery(),
            Some((1, &Delivery::Failed("no thread".into())))
        );
        events.borrow_mut().extend([
            Event::Started { prompt: None },
            Event::Broken("socket closed".into()),
            // Nothing after a break is believed.
            Event::Ready(None),
        ]);
        let pumped = link.pump(false);
        assert_eq!(pumped.broke.as_deref(), Some("socket closed"));
        assert_eq!(link.phase(), &Phase::Broken("socket closed".into()));
        assert!(!link.running());
        let err = link.send("again").unwrap_err();
        assert!(
            err.contains("socket closed") && err.contains("restart"),
            "{err}"
        );
        assert_eq!(link.info().state, "broken");
    }

    #[test]
    fn questions_open_and_settle_and_approvals_die_with_their_turn() {
        let (mut link, events) = fake(false);
        events.borrow_mut().extend([
            Event::Ready(None),
            Event::Started { prompt: None },
            Event::Asked(question(false)),
        ]);
        assert!(link.pump(false).asked);
        assert_eq!(link.question().map(|q| q.id.as_str()), Some("q1"));
        events
            .borrow_mut()
            .push(Event::Settled(Some("other".into())));
        link.pump(false);
        assert!(link.question().is_some(), "another question's settlement");
        events.borrow_mut().push(Event::Settled(Some("q1".into())));
        link.pump(false);
        assert!(link.question().is_none());
        assert!(link.answer(Some(0), "").is_err());

        events.borrow_mut().extend([
            Event::Asked(question(false)),
            Event::Ended {
                reply: None,
                failure: Some("interrupted".into()),
            },
        ]);
        link.pump(false);
        assert!(link.question().is_none());
        assert_eq!(link.failure(), Some("interrupted"));

        // A question asked as the turn's last word outlives it.
        let mut last_word = question(true);
        last_word.lasting = true;
        events.borrow_mut().extend([
            Event::Started { prompt: None },
            Event::Asked(last_word),
            Event::Ended {
                reply: None,
                failure: None,
            },
        ]);
        link.pump(false);
        assert!(link.question().is_some());
    }

    #[test]
    fn prompts_compare_by_their_words() {
        assert!(same_prompt("Fix  the\nparser", "fix the parser"));
        assert!(same_prompt(
            "fix the parser\n\n<system-reminder>x</system-reminder>",
            "fix the parser"
        ));
        assert!(!same_prompt("", "fix"));
        assert!(!same_prompt("write docs", "fix the parser"));
        // Claude's wrapping of a pasted multi-line prompt.
        assert!(same_prompt(
            "<pasted_content id=\"a1b2\">\nfix the parser\nand the lexer\n</pasted_content>",
            "fix the parser\nand the lexer"
        ));
    }
}
