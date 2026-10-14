//! navigator: a driver model codes while a second, cheaper model reads every edit as it is typed
//! and cuts the driver off mid-edit with a one-line correction when it breaks the house rules.
//!
//! ```sh
//! HARNESS_PROVIDER=openai OPENAI_API_KEY=... OPENAI_BASE_URL=... \
//! HARNESS_MODEL=driver-model HARNESS_FAST_MODEL=navigator-model \
//! cargo run -p navigator -- [--repo PATH] [--task TEXT] [--rules TEXT]
//! ```
//!
//! Without `--repo` it works on a fresh git copy of the showcase ledger fixture. Without
//! `HARNESS_PROVIDER=openai` it uses the Anthropic provider from `ANTHROPIC_*`.

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use anyhow::Context as _;
use anyhow::bail;
use harness_core::ModelParams;
use harness_core::Provider;
use harness_openai::OpenAIBuilder;
use showcase_term as term;

const TASK: &str = "Implement TASKS.md item 2: `report --csv` prints the report as CSV \
(`category,amount`), amounts as plain decimals (`-899.00`), with the balance as the last row. \
Add a test for it.";

const RULES: &str = "\
1. Amounts reuse Money's formatting: the sign and divmod logic of `Money.__str__` lives in one \
place. A new format shares it with `__str__` (say, `__str__` built on a new method) and never \
copies it. No `cents / 100` or float arithmetic on amounts anywhere.
2. Tests go in the existing modules, tests/test_book.py and tests/test_money.py; no new files.
3. No new dependencies: the standard library only.
4. Keep the CLI flags as specified: exactly `report --csv`, nothing else new.";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (mut repo, mut task, mut rules) = (None, TASK.to_string(), RULES.to_string());
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--repo" => repo = Some(PathBuf::from(value()?)),
            "--task" => task = value()?,
            "--rules" => rules = value()?,
            _ => bail!("usage: navigator [--repo PATH] [--task TEXT] [--rules TEXT]"),
        }
    }
    let repo = match repo {
        Some(repo) => std::path::absolute(repo)?,
        None => term::fixture("navigator")?,
    };
    term::note(format!("repo: {}", repo.display()));
    term::note(format!("house rules (the navigator's alone):\n{rules}"));

    let (driver, navigator) = providers()?;
    let driver_params = ModelParams { max_tokens: Some(term::MAX_TOKENS), ..Default::default() };
    let mut navigator_params = ModelParams { max_tokens: Some(2048), ..Default::default() };
    navigator_params.extra.insert("thinking".into(), serde_json::json!({"type": "disabled"}));

    let pairing = navigator::Pairing {
        repo: repo.clone(),
        task,
        rules,
        driver,
        driver_params,
        navigator,
        navigator_params,
    };
    let report = navigator::run(pairing).await?;

    match &report.reply {
        Ok(_) => term::note("driver finished"),
        Err(e) => term::note(format!("driver failed: {e}")),
    }
    let (reads, cuts) = (report.checks, report.cuts.len());
    let refused = cuts - report.mid_stream;
    term::note(format!(
        "navigator: {reads} reads, {} cut mid-stream, {refused} refused at the gate",
        report.mid_stream
    ));
    for (n, cut) in report.cuts.iter().enumerate() {
        term::note(format!("  ✂ {}: {cut}", n + 1));
    }
    let tests = Command::new("python3")
        .args(["-m", "unittest", "discover", "-s", "tests", "-q"])
        .current_dir(&repo)
        .output()?;
    term::note(format!("tests: {}", if tests.status.success() { "pass" } else { "FAIL" }));
    term::note(git(&repo, &["diff", "--stat"])?);
    Ok(())
}

/// The driver's provider for `HARNESS_MODEL` and the navigator's for `HARNESS_FAST_MODEL`.
fn providers() -> anyhow::Result<(Arc<dyn Provider>, Arc<dyn Provider>)> {
    if std::env::var("HARNESS_PROVIDER").as_deref() != Ok("openai") {
        return Ok((term::provider()?, term::fast_provider()?));
    }
    let model = std::env::var("HARNESS_MODEL").context("set HARNESS_MODEL to a model id")?;
    let fast = std::env::var("HARNESS_FAST_MODEL").unwrap_or_else(|_| model.clone());
    let openai = |model: String| -> anyhow::Result<Arc<dyn Provider>> {
        Ok(Arc::new(OpenAIBuilder::from_env()?.default_model(model).build()?))
    };
    Ok((openai(model)?, openai(fast)?))
}

fn git(repo: &Path, args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("git").args(args).current_dir(repo).output()?;
    anyhow::ensure!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim_end().to_string())
}
