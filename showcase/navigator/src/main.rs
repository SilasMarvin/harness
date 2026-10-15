//! navigator: a driver agent codes while a navigator agent, who alone knows the house rules,
//! reviews each edit after it lands and tells the driver when one needs changing.
//!
//! ```sh
//! HARNESS_MODEL=driver-model HARNESS_FAST_MODEL=navigator-model \
//! cargo run -p navigator -- [--repo PATH] [--task TEXT] [--rules TEXT]
//! ```
//!
//! Without `--repo` it works on a fresh git copy of the showcase ledger fixture.
//! `examples/README.md` lists the environment variables.

use std::path::PathBuf;
use std::process::Command;

use anyhow::Context as _;
use anyhow::bail;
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

    let pairing = navigator::Pairing {
        repo: repo.clone(),
        task,
        rules,
        driver: term::provider(16_000)?,
        navigator: term::fast_provider(16_000)?,
    };
    let report = navigator::run(pairing).await?;

    match &report.reply {
        Ok(_) => term::note("driver finished"),
        Err(e) => term::note(format!("driver failed: {e}")),
    }
    let notes = report.notes.len();
    term::note(format!(
        "navigator: {} edits reviewed, {notes} messages to the driver",
        report.edits
    ));
    for (n, note) in report.notes.iter().enumerate() {
        term::note(format!("  ✉ {}: {note}", n + 1));
    }
    for (name, usage) in [("driver", report.driver), ("navigator", report.navigator)] {
        let tokens = usage.tokens;
        term::note(format!(
            "{name}: {} model calls, {} input tokens ({} cached), {} output",
            usage.model_calls,
            tokens.total_input(),
            tokens.cache_read_input_tokens,
            tokens.output_tokens
        ));
    }
    let tests = Command::new("python3")
        .args(["-m", "unittest", "discover", "-s", "tests", "-q"])
        .current_dir(&repo)
        .output()?;
    term::note(format!("tests: {}", if tests.status.success() { "pass" } else { "FAIL" }));
    let stat = Command::new("git").args(["status", "--short"]).current_dir(&repo).output()?;
    term::note(String::from_utf8_lossy(&stat.stdout).trim_end());
    Ok(())
}
