//! The agy backend of the aux layer: ONE dedicated Agy session that takes
//! over every aux job (judging, image tagging, memory work, flood
//! summaries) when no gateway is configured.
//!
//! Why one session for everything (the operator's design call): the same
//! "mind" sees the pictures, keeps the memory and makes the judgements,
//! so its outputs stay consistent with each other. The price is
//! serialisation — jobs queue behind each other — and callers keep their
//! fail-open behaviour on timeouts, exactly as with an unreachable
//! gateway.
//!
//! Mechanics: the session is an ordinary resident Agy session in its own
//! workspace (`__aux__` next to the per-group project dirs), driven
//! directly — a prompt is delivered, then the conversation's step stream
//! is polled until the model step settles, and its text is the answer.
//! No MCP scope is pinned on it, so the reply tools stay unusable from
//! this session; it can only answer text. Rotation follows the same
//! conversation turn limit as the group sessions.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;

use crate::agent::resident::{DbStepReader, ResidentConfig, ResidentSession};
use crate::agent::step_stream::parse_steps;
use crate::error::ErrorClass;
/// Pinned system prompt for memory compaction. Byte-identical on every
/// call so the upstream cache stays warm. (Moved here from the gateway
/// adapter when the gateway was removed: the memory session is the only
/// consumer the prompt ever had in production.)
pub const SUMMARY_SYSTEM: &str =
    "You compress group memory notes into a short summary. Output JSON only.";
use crate::memory::compaction::SummaryModel;

/// Per-call deadlines. Agy turns are far slower than gateway calls, and
/// every caller already fails open, so a deadline expiry costs one aux
/// job, never a group turn.
const SUMMARY_TIMEOUT: Duration = Duration::from_secs(150);
const POLL_INTERVAL: Duration = Duration::from_millis(400);
/// Polls with an unchanged step stream before a model text counts as
/// the finished answer. Four polls (~1.6 s of byte-stability): two proved
/// too few in production — on 2026-11-11 a group's compaction failed
/// `malformed` twice while the model's final step text was a fully valid
/// summary, i.e. the client had settled on an earlier stable state of the
/// still-growing answer.
const SETTLE_POLLS: u8 = 4;

/// Decides when a polled step stream counts as settled on an answer.
///
/// The step *count* can sit still while the model step's text is still
/// streaming in (the row is rewritten in place), so settling on the count
/// alone can return a truncated answer: on 2026-11-06 a compaction summary
/// came back as a half-written JSON and the job failed with
/// `aux_bad_output`. Settling therefore requires the answer text itself to
/// be byte-identical across consecutive polls, with no new steps either.
#[derive(Debug, Default)]
struct SettleTracker {
    last: Option<(usize, String)>,
    stable: u8,
}

impl SettleTracker {
    /// Observe one poll; returns true once the same (event count, answer)
    /// pair has been seen for `SETTLE_POLLS` consecutive polls.
    fn observe(&mut self, event_count: usize, answer: Option<&str>) -> bool {
        let Some(answer) = answer else {
            self.last = None;
            self.stable = 0;
            return false;
        };
        let snap = (event_count, answer.to_string());
        if self.last.as_ref() == Some(&snap) {
            self.stable += 1;
        } else {
            self.last = Some(snap);
            self.stable = 0;
        }
        self.stable >= SETTLE_POLLS
    }
}

#[derive(Debug, Clone)]
pub struct AgyAuxConfig {
    pub bin: PathBuf,
    pub home: PathBuf,
    pub workspace: PathBuf,
    pub model: String,
    /// Rotate the aux conversation after this many delivered jobs.
    pub turn_limit: i64,
}

/// Marks an aux call as abandoned if its future is dropped before it
/// finishes.
///
/// Callers wrap aux calls in their own `tokio::time::timeout` (the digest
/// budget is at most 25 s, consolidation 120 s, against our 150 s), and
/// a timeout drops the `ask` future mid-poll. Before this guard existed a
/// dropped call skipped every line after its `.await`: the job was never
/// counted, the session never rotated, and the half-finished generation
/// kept running in the same conversation. In production one aux
/// conversation absorbed 1169 prompts in three days with an average
/// context of ~158k tokens per request (2026-11-13 to 11-16).
struct AbandonGuard {
    flag: Arc<AtomicBool>,
    armed: bool,
}

impl AbandonGuard {
    fn arm(flag: &Arc<AtomicBool>) -> Self {
        Self {
            flag: Arc::clone(flag),
            armed: true,
        }
    }

    /// The call ran to completion (success or error): nothing to clean up.
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for AbandonGuard {
    fn drop(&mut self) {
        if self.armed {
            self.flag.store(true, Ordering::Relaxed);
        }
    }
}

/// Whether the next job must start in a fresh conversation: the previous
/// call was abandoned mid-generation, or the conversation has taken its
/// full share of jobs.
fn needs_fresh_session(previous_abandoned: bool, delivered: i64, turn_limit: i64) -> bool {
    previous_abandoned || delivered >= turn_limit.max(1)
}

/// The session-driving seam: production drives a real resident session,
/// tests drive a fake.
#[async_trait]
trait AuxDriver: Send + std::fmt::Debug {
    async fn ask(&mut self, prompt: &str, timeout: Duration) -> Result<String, ErrorClass>;
}

struct ResidentDriver {
    config: AgyAuxConfig,
    session: Option<ResidentSession>,
    /// Jobs delivered into the current conversation, counted at delivery so
    /// a call its caller abandons still counts toward rotation.
    turns: i64,
    /// Set by [`AbandonGuard`] when a call's future is dropped before it
    /// finished; read and cleared by the next call.
    abandoned: Arc<AtomicBool>,
}

impl std::fmt::Debug for ResidentDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResidentDriver")
            .field("turns", &self.turns)
            .field("session_live", &self.session.is_some())
            .finish_non_exhaustive()
    }
}

impl ResidentDriver {
    fn new(config: AgyAuxConfig) -> Self {
        Self {
            config,
            session: None,
            turns: 0,
            abandoned: Arc::new(AtomicBool::new(false)),
        }
    }

    async fn ensure_session(&mut self) -> Result<(), ErrorClass> {
        if self.session.is_some() {
            return Ok(());
        }
        let workspace = self.config.workspace.clone();
        tokio::fs::create_dir_all(&workspace)
            .await
            .map_err(|_| ErrorClass::Unavailable)?;
        let agents_md = workspace.join("AGENTS.md");
        if !agents_md.exists() {
            let _ = tokio::fs::write(
                &agents_md,
                "You are a utility model serving another program. Answer each \
                 request exactly as instructed, with no extra commentary. \
                 When image files are referenced with @path, look at them. \
                 Never call reply or memory tools.\n",
            )
            .await;
        }
        let config = ResidentConfig {
            bin: self.config.bin.clone(),
            home: self.config.home.clone(),
            workspace,
            model: self.config.model.clone(),
            effort: crate::agent::agy::AGY_EFFORT.to_string(),
            conversation_id: None,
            deliver_timeout_s: 45,
            memory_scope: None,
        };
        let session = ResidentSession::spawn(&config, "aux", Arc::new(DbStepReader))
            .await
            .map_err(|_| ErrorClass::Unavailable)?;
        self.session = Some(session);
        self.turns = 0;
        Ok(())
    }

    async fn drop_session(&mut self) {
        if let Some(session) = self.session.take() {
            session.close().await;
        }
        self.turns = 0;
    }
}

#[async_trait]
impl AuxDriver for ResidentDriver {
    async fn ask(&mut self, prompt: &str, timeout: Duration) -> Result<String, ErrorClass> {
        let previous_abandoned = self.abandoned.swap(false, Ordering::Relaxed);
        if self.session.is_some()
            && needs_fresh_session(previous_abandoned, self.turns, self.config.turn_limit)
        {
            if previous_abandoned {
                // The abandoned answer may still be generating; stop it so it
                // does not keep spending quota on a reply nobody will read.
                if let Some(session) = self.session.as_ref() {
                    let _ = session.interrupt_generation(Duration::from_secs(3)).await;
                }
            }
            self.drop_session().await;
        }
        let guard = AbandonGuard::arm(&self.abandoned);
        let result = self.ask_in_session(prompt, timeout).await;
        guard.disarm();
        result
    }
}

impl ResidentDriver {
    async fn ask_in_session(
        &mut self,
        prompt: &str,
        timeout: Duration,
    ) -> Result<String, ErrorClass> {
        self.ensure_session().await?;
        let session = self.session.as_ref().expect("session ensured");
        let receipt = match session.deliver(prompt).await {
            Ok(receipt) => receipt,
            Err(_) => {
                self.drop_session().await;
                return Err(ErrorClass::Unavailable);
            }
        };
        self.turns += 1;
        let session = self.session.as_ref().expect("session ensured");
        let deadline = tokio::time::Instant::now() + timeout;
        let mut settle = SettleTracker::default();
        loop {
            if tokio::time::Instant::now() >= deadline {
                let _ = session.interrupt_generation(Duration::from_secs(3)).await;
                self.drop_session().await;
                return Err(ErrorClass::AuxFailed);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
            let parsed = match parse_steps(&receipt.db_path).await {
                Ok(parsed) => parsed,
                Err(_) => continue,
            };
            let mut answer: Option<String> = None;
            for event in &parsed.events {
                if event.idx <= receipt.step_idx {
                    continue;
                }
                if event.is_kind("error") {
                    crate::agent::provider_guard::observe([event.text.as_str()], crate::now_unix());
                    self.drop_session().await;
                    return Err(ErrorClass::AuxFailed);
                }
                if event.is_kind("agent_text") {
                    answer = Some(event.text.clone());
                }
            }
            if settle.observe(parsed.events.len(), answer.as_deref()) {
                return Ok(answer.expect("settled answer"));
            }
        }
    }
}

/// The aux provider backed by the single Agy session.
impl std::fmt::Debug for AgyAuxClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgyAuxClient")
            .field("workspace", &self.workspace)
            .field("degraded", &self.degraded.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

pub struct AgyAuxClient {
    workspace: PathBuf,
    driver: tokio::sync::Mutex<Box<dyn AuxDriver>>,
    degraded: AtomicBool,
    image_seq: std::sync::atomic::AtomicU64,
}

impl AgyAuxClient {
    pub fn new(config: AgyAuxConfig) -> Self {
        let workspace = config.workspace.clone();
        Self {
            workspace,
            driver: tokio::sync::Mutex::new(Box::new(ResidentDriver::new(config))),
            degraded: AtomicBool::new(false),
            image_seq: std::sync::atomic::AtomicU64::new(0),
        }
    }

    #[cfg(test)]
    fn with_driver(workspace: PathBuf, driver: Box<dyn AuxDriver>) -> Self {
        Self {
            workspace,
            driver: tokio::sync::Mutex::new(driver),
            degraded: AtomicBool::new(false),
            image_seq: std::sync::atomic::AtomicU64::new(0),
        }
    }

    async fn ask(&self, prompt: &str, timeout: Duration) -> Result<String, ErrorClass> {
        let result = self.driver.lock().await.ask(prompt, timeout).await;
        self.degraded.store(result.is_err(), Ordering::Relaxed);
        result
    }
}

impl AgyAuxClient {
    /// Cheap liveness for the health snapshot and the spontaneous
    /// engine's gate: the session has not degraded.
    pub async fn healthy(&self) -> bool {
        !self.degraded.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl SummaryModel for AgyAuxClient {
    async fn summarise(&self, prompt: String) -> Result<String, ErrorClass> {
        self.ask(&format!("{SUMMARY_SYSTEM}\n\n{prompt}"), SUMMARY_TIMEOUT)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    #[derive(Debug)]
    struct FakeDriver {
        prompts: Arc<StdMutex<Vec<String>>>,
        reply: String,
    }

    #[async_trait]
    impl AuxDriver for FakeDriver {
        async fn ask(&mut self, prompt: &str, _timeout: Duration) -> Result<String, ErrorClass> {
            self.prompts.lock().unwrap().push(prompt.to_string());
            Ok(self.reply.clone())
        }
    }

    fn client(reply: &str) -> (AgyAuxClient, tempfile::TempDir, Arc<StdMutex<Vec<String>>>) {
        let dir = tempfile::tempdir().expect("tmp");
        let prompts = Arc::new(StdMutex::new(Vec::new()));
        let client = AgyAuxClient::with_driver(
            dir.path().to_path_buf(),
            Box::new(FakeDriver {
                prompts: Arc::clone(&prompts),
                reply: reply.to_string(),
            }),
        );
        (client, dir, prompts)
    }

    #[tokio::test]
    async fn summary_uses_the_pinned_summary_system() {
        let (client, _dir, prompts) = client("{}");
        client.summarise("fold this".to_string()).await.expect("ok");
        let prompts = prompts.lock().unwrap();
        assert!(prompts[0].starts_with(SUMMARY_SYSTEM));
        assert!(prompts[0].ends_with("fold this"));
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    /// The production failure: the caller's `tokio::time::timeout` drops the
    /// call mid-poll, and that must still leave a mark for the next call.
    #[tokio::test]
    async fn a_call_dropped_by_its_callers_timeout_is_marked_abandoned() {
        let flag = Arc::new(AtomicBool::new(false));
        let call = {
            let flag = Arc::clone(&flag);
            async move {
                let guard = AbandonGuard::arm(&flag);
                tokio::time::sleep(Duration::from_secs(3600)).await;
                guard.disarm();
            }
        };
        let outcome = tokio::time::timeout(Duration::from_millis(20), call).await;
        assert!(outcome.is_err(), "调用方超时应当取消调用");
        assert!(flag.load(Ordering::Relaxed), "被取消的调用必须留下标记");
    }

    #[tokio::test]
    async fn a_call_that_finishes_leaves_no_mark() {
        let flag = Arc::new(AtomicBool::new(false));
        let guard = AbandonGuard::arm(&flag);
        tokio::task::yield_now().await;
        guard.disarm();
        assert!(!flag.load(Ordering::Relaxed));
    }

    #[test]
    fn a_fresh_session_follows_an_abandoned_call_or_a_full_conversation() {
        assert!(!needs_fresh_session(false, 0, 20));
        assert!(!needs_fresh_session(false, 19, 20));
        assert!(needs_fresh_session(false, 20, 20), "满额后下一次必须换会话");
        assert!(needs_fresh_session(true, 1, 20), "上一次被放弃就换会话");
        // A non-positive limit still rotates after every job rather than never.
        assert!(needs_fresh_session(false, 1, 0));
    }
}

#[cfg(test)]
mod settle_tests {
    use super::*;

    #[test]
    fn growing_text_does_not_settle() {
        let mut t = SettleTracker::default();
        assert!(!t.observe(5, Some("{\"summary\":\"本群")));
        // Text still streaming in under the same step count: must not settle.
        assert!(!t.observe(5, Some("{\"summary\":\"本群是以高达为核心的交流群\"}")));
        assert!(!t.observe(5, Some("{\"summary\":\"本群是以高达为核心的交流群\"}")));
        assert!(!t.observe(5, Some("{\"summary\":\"本群是以高达为核心的交流群\"}")));
        assert!(!t.observe(5, Some("{\"summary\":\"本群是以高达为核心的交流群\"}")));
        assert!(t.observe(5, Some("{\"summary\":\"本群是以高达为核心的交流群\"}")));
    }

    #[test]
    fn new_steps_reset_settling() {
        let mut t = SettleTracker::default();
        assert!(!t.observe(5, Some("done")));
        assert!(!t.observe(6, Some("done")));
        assert!(!t.observe(6, Some("done")));
        assert!(!t.observe(6, Some("done")));
        assert!(!t.observe(6, Some("done")));
        assert!(t.observe(6, Some("done")));
    }

    #[test]
    fn missing_answer_resets_settling() {
        let mut t = SettleTracker::default();
        assert!(!t.observe(5, Some("done")));
        assert!(!t.observe(5, None));
        assert!(!t.observe(5, Some("done")));
        assert!(!t.observe(5, Some("done")));
        assert!(!t.observe(5, Some("done")));
        assert!(!t.observe(5, Some("done")));
        assert!(t.observe(5, Some("done")));
    }
}
