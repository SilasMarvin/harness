//! Two typed tools: `FileSize`, which reads a file's size, and `Notepad`, which keeps the notes
//! the model writes across calls. A token budget and a turn limit bound what the agent can spend.
//!
//! Environment:
//! - `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` (one required): sent as `x-api-key` or as a
//!   bearer token
//! - `ANTHROPIC_BASE_URL` (optional): Anthropic-compatible endpoint
//! - `HARNESS_MODEL` (required): model id

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;

use anyhow::Context;
use anyhow::Result;
use harness_anthropic::AnthropicBuilder;
use harness_core::Agent;
use harness_core::Cx;
use harness_core::Harness;
use harness_core::NoopJournal;
use harness_core::Tool;
use harness_core::ToolError;
use harness_middleware::Budget;
use harness_middleware::TurnLimit;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::Turns;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

// The model sees each field's `///` comment as its description.
#[derive(Deserialize, JsonSchema)]
struct FileSizeInput {
    /// Path of the file, relative to the working directory.
    path: String,
}

#[derive(Serialize, JsonSchema)]
struct FileSizeOutput {
    /// The file's size in bytes.
    bytes: u64,
}

#[derive(Deserialize, JsonSchema)]
struct Note {
    /// The text to write down.
    text: String,
}

#[derive(Serialize, JsonSchema)]
struct Saved {
    /// How many notes the notepad holds, this one included.
    notes: usize,
}

struct FileSize;

impl Tool for FileSize {
    type Input = FileSizeInput;
    type Output = FileSizeOutput;

    fn name(&self) -> &str {
        "file_size"
    }

    fn description(&self) -> &str {
        "The size of a file in bytes."
    }

    // A failed `metadata` becomes a failed call, which the model sees as the error's message.
    async fn call(&self, input: FileSizeInput, _cx: Cx) -> Result<FileSizeOutput, ToolError> {
        let metadata = tokio::fs::metadata(&input.path).await.map_err(ToolError::message)?;
        Ok(FileSizeOutput { bytes: metadata.len() })
    }
}

#[derive(Default)]
struct Notepad {
    notes: Mutex<Vec<String>>,
}

impl Tool for Notepad {
    type Input = Note;
    type Output = Saved;

    fn name(&self) -> &str {
        "write_note"
    }

    fn description(&self) -> &str {
        "Write a note on the notepad, for the user to read after the conversation."
    }

    async fn call(&self, input: Note, _cx: Cx) -> Result<Saved, ToolError> {
        let mut notes = self.notes.lock().expect("no call panics holding the notes");
        notes.push(input.text);
        Ok(Saved { notes: notes.len() })
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let model = std::env::var("HARNESS_MODEL").context("set HARNESS_MODEL to a model id")?;
    let provider = Arc::new(AnthropicBuilder::from_env()?.model(model).max_tokens(16_000).build()?);
    let prompt = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "How large is Cargo.toml? Write the answer on the notepad.".to_string());

    let notepad = Arc::new(Notepad::default());

    let turns = Turns {
        on_max_tokens: OnMaxTokens::Continue {
            in_a_row: NonZeroU32::new(3).unwrap(),
            prompt: CONTINUE_PROMPT.into(),
        },
        max_turns: None,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    };
    let agent = Agent::new(provider, Arc::new(Chat::new(turns)))
        .tool(Arc::new(FileSize))
        .tool(notepad.clone())
        .layer_model(Arc::new(Budget::new().max_total_tokens(100_000, 0)))
        .layer_model(Arc::new(TurnLimit::new(8)));

    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let handle = harness.spawn(agent).prompt(&prompt).execute().await?;
    let reply = handle.join().await?;
    harness.shutdown().await;

    println!("{}", reply.text());
    for note in notepad.notes.lock().expect("the agent has finished").iter() {
        println!("note: {note}");
    }
    Ok(())
}
