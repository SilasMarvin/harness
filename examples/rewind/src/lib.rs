//! The [`Rewind`] policy: a coding agent whose failed attempts are cut out of its context.
//!
//! An attempt runs until the model ends its turn; then the [`Workspace`] check runs. An attempt
//! that uses up its turns, or whose reply hits the token limit, fails without a check. On failure
//! the model writes a one-line [`Lesson`], the files go back to the workspace's base commit, and
//! the context is checkpointed back to the task followed by one message listing every lesson so
//! far.

use std::borrow::Cow;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::CustomEvent;
use harness_core::Error;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Session;
use harness_core::StopReason;
use harness_core::ToolChoice;
use harness_policies::Turns;
use harness_policies::run_until_end_turn;
use serde::Deserialize;
use serde::Serialize;
use tokio::process::Command;

const REPORT_LINES: usize = 80;
const LESSON_MAX: usize = 240;
const CHECK_TIMEOUT: Duration = Duration::from_secs(300);

/// Durable: what attempt `attempt` taught, kept in every later attempt's context.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Lesson {
    pub attempt: u32,
    pub text: String,
}

impl CustomEvent for Lesson {
    const KIND: &'static str = "rewind.lesson";
}

/// Durable: how attempt `attempt` ended; `report` is the check's output tail when it failed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Verdict {
    pub attempt: u32,
    pub passed: bool,
    pub report: String,
}

impl CustomEvent for Verdict {
    const KIND: &'static str = "rewind.verdict";
}

/// A git working tree, the commit attempts start from, and the command that judges an attempt.
pub struct Workspace {
    dir: PathBuf,
    check: String,
    base: String,
    timeout: Duration,
}

impl Workspace {
    /// The workspace at `dir`, judged by `check` (run with `sh -c` in `dir`, passing on exit 0
    /// within five minutes), with its current `HEAD` as the base. Fails if `dir` is not a git
    /// repository or has uncommitted changes, which a reset would destroy.
    pub async fn open(dir: impl Into<PathBuf>, check: impl Into<String>) -> anyhow::Result<Self> {
        let dir = dir.into();
        let base = git(&dir, &["rev-parse", "HEAD"]).await?.trim().to_string();
        let status = git(&dir, &["status", "--porcelain"]).await?;
        anyhow::ensure!(status.trim().is_empty(), "{} has uncommitted changes", dir.display());
        Ok(Self { dir, check: check.into(), base, timeout: CHECK_TIMEOUT })
    }

    /// Fail a check still running after `timeout`, killing its processes.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The base commit.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// Run the check: `Ok` when it passes, otherwise the last lines of its output.
    pub async fn check(&self) -> anyhow::Result<std::result::Result<(), String>> {
        let child = Command::new("sh")
            .arg("-c")
            .arg(&self.check)
            .current_dir(&self.dir)
            .process_group(0)
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let group = child.id().map(|pid| format!("-{pid}"));
        let Ok(out) = tokio::time::timeout(self.timeout, child.wait_with_output()).await else {
            if let Some(group) = group {
                Command::new("kill").args(["-KILL", "--", &group]).status().await?;
            }
            return Ok(Err(format!("The check timed out after {:?}.", self.timeout)));
        };
        let out = out?;
        if out.status.success() {
            return Ok(Ok(()));
        }
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        let lines: Vec<&str> = text.lines().collect();
        Ok(Err(lines[lines.len().saturating_sub(REPORT_LINES)..].join("\n")))
    }

    /// Put every file back as it is at the base commit, removing untracked ones.
    pub async fn reset(&self) -> anyhow::Result<()> {
        git(&self.dir, &["reset", "--hard", "-q", &self.base]).await?;
        git(&self.dir, &["clean", "-fdq"]).await?;
        Ok(())
    }
}

async fn git(dir: &PathBuf, args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new("git").args(args).current_dir(dir).output().await?;
    anyhow::ensure!(
        out.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Runs the agent's task in attempts, each a turn loop under `turns`, checking each with the
/// workspace. An attempt that exceeds `turns.max_turns`, or fails on a reply cut off at the token
/// limit, fails without a check. With `rewind` off, a failure is reported in place and the attempt
/// continues in the same context and files, as a plain agent loop would.
pub struct Rewind {
    pub workspace: Workspace,
    pub attempts: u32,
    pub turns: Turns,
    pub rewind: bool,
}

#[async_trait]
impl Policy for Rewind {
    fn name(&self) -> Cow<'static, str> {
        "Rewind".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let task = session
            .history()
            .last()
            .cloned()
            .ok_or_else(|| Error::Policy("rewind needs a task".into()))?;
        let mut lessons = Vec::new();
        for attempt in 1..=self.attempts {
            let reply = self.attempt(session).await?;
            let verdict = match &reply {
                Ok(_) => self.workspace.check().await.map_err(policy_error)?,
                Err(why) => Err(why.clone()),
            };
            let report = verdict.clone().err().unwrap_or_default();
            session
                .cx()
                .record(&Verdict { attempt, passed: verdict.is_ok(), report: report.clone() })
                .await?;
            if let (Ok(reply), Ok(())) = (reply, verdict) {
                return Ok(reply);
            }
            if attempt == self.attempts {
                break;
            }
            if !self.rewind {
                session
                    .push(Message::user(format!("The attempt failed:\n{report}\nFix it.")))
                    .await?;
                continue;
            }
            let text = lesson(session, &report).await?;
            session.cx().record(&Lesson { attempt, text: text.clone() }).await?;
            lessons.push(text);
            self.workspace.reset().await.map_err(policy_error)?;
            let note = Arc::new(Message::user(retry_note(&lessons)));
            session.push(note.clone()).await?;
            let at = session.history().iter().position(|m| Arc::ptr_eq(m, &task));
            let at = at.ok_or_else(|| Error::Policy("the task left the context".into()))?;
            let mut kept = session.history()[..=at].to_vec();
            kept.push(note);
            session.checkpoint_context(kept).await?;
        }
        Err(Error::Policy(format!("no attempt passed the check in {}", self.attempts)))
    }
}

impl Rewind {
    /// The final reply of the attempt, or why it ended without one: it ran out of turns, or a
    /// reply was cut off at its token limit.
    async fn attempt(
        &self,
        session: &mut Session,
    ) -> Result<std::result::Result<Arc<Message>, String>> {
        match run_until_end_turn(session, &self.turns, |_| {}).await {
            Ok(reply) => Ok(Ok(reply)),
            Err(Error::BudgetExceeded { limit, max, .. }) if limit == "turns" => {
                Ok(Err(format!("The attempt used all {max} of its model turns.")))
            }
            Err(Error::UnexpectedStop(StopReason::MaxTokens)) => {
                Ok(Err("A reply hit its output token limit before finishing.".into()))
            }
            Err(e) => Err(e),
        }
    }
}

/// Ask the model, over the failed attempt's whole context, for one line to carry forward. The
/// reply is sampled, not appended.
async fn lesson(session: &mut Session, report: &str) -> Result<String> {
    let mut request = session.build_request().await?;
    request.messages.push(Arc::new(Message::user(format!(
        "STOP. This attempt failed and is about to be erased: the files will be reset and you \
         will start over with no memory of it. The check said:\n\n{report}\n\nReply with ONE \
         sentence of at most 25 words and no tool call: the lesson for your next attempt, \
         naming what went wrong and what to do instead."
    ))));
    request.params.tool_choice = ToolChoice::None;
    let outcome = session.sample(request).await?;
    let text = outcome.message.text().split_whitespace().collect::<Vec<_>>().join(" ");
    Ok(match text.char_indices().nth(LESSON_MAX) {
        _ if text.is_empty() => {
            report.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("it failed").to_string()
        }
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text,
    })
}

fn retry_note(lessons: &[String]) -> String {
    let list: Vec<String> =
        lessons.iter().enumerate().map(|(i, l)| format!("{}. {l}", i + 1)).collect();
    format!(
        "You have attempted this task before and failed the check; those attempts were erased \
         and every file is back to how it started. Lessons from them:\n{}\n\nStart again, \
         applying every lesson.",
        list.join("\n")
    )
}

fn policy_error(error: anyhow::Error) -> Error {
    Error::Policy(format!("{error:#}"))
}
