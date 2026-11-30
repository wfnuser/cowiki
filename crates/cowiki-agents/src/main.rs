use cowiki_agents::batch::{run_batch, Batch, BatchMode, BatchReport};
use cowiki_agents::coordinator::{self, Config, Mode};
use cowiki_agents::llm::{CacheMode, ChatModel, OpenAiCompatible};
use cowiki_agents::plan::Request;
use cowiki_agents::wiki::StagedWiki;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "usage:
  cowiki-agents run   --wiki <dir> --request <request.json> --out <dir>
                      [--mode coordinated|static|single|no-deps] [--workers 2]
  cowiki-agents batch --wiki <dir> --batch <batch.json> --out <dir>
                      [--mode coordinated|independent|queue] [--workers N (default: one per member)]
common options:
  [--max-cost USD] [--reserve-cost USD] [--max-tool-calls N]
  [--cache <dir>] [--cache-mode record|replay|off]

Environment: DEEPSEEK_API_KEY (not needed with --cache-mode replay),
optional DEEPSEEK_BASE_URL and DEEPSEEK_MODEL (default deepseek-chat).";

fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

struct Args {
    command: String,
    wiki: PathBuf,
    input: PathBuf,
    out: PathBuf,
    mode: Option<String>,
    workers: Option<usize>,
    cache: Option<PathBuf>,
    cache_mode: CacheMode,
    config: Config,
}

fn parse(args: Vec<String>) -> Result<Args, String> {
    let command = args.first().cloned().unwrap_or_default();
    if command != "run" && command != "batch" {
        return Err(USAGE.into());
    }
    let (mut wiki, mut input, mut out, mut mode, mut workers, mut cache) =
        (None, None, None, None, None, None);
    let mut cache_mode = CacheMode::Record;
    let mut config = Config::default();
    let mut it = args[1..].iter();
    while let Some(flag) = it.next() {
        let mut value = || {
            it.next()
                .cloned()
                .ok_or(format!("{flag} needs a value\n\n{USAGE}"))
        };
        let float = |v: String| v.parse::<f64>().map_err(|e| format!("{flag}: {e}"));
        match flag.as_str() {
            "--wiki" => wiki = Some(PathBuf::from(value()?)),
            "--request" | "--batch" => input = Some(PathBuf::from(value()?)),
            "--out" => out = Some(PathBuf::from(value()?)),
            "--mode" => mode = Some(value()?),
            "--workers" => {
                workers = Some(
                    value()?
                        .parse::<usize>()
                        .map_err(|e| format!("{flag}: {e}"))?,
                )
            }
            "--max-cost" => config.budget.max_cost_usd = float(value()?)?,
            "--reserve-cost" => config.budget.reserve_cost_usd = float(value()?)?,
            "--max-tool-calls" => {
                config.budget.max_tool_calls = value()?
                    .parse::<u64>()
                    .map_err(|e| format!("{flag}: {e}"))?
            }
            "--cache" => cache = Some(PathBuf::from(value()?)),
            "--cache-mode" => {
                cache_mode = match value()?.as_str() {
                    "record" => CacheMode::Record,
                    "replay" => CacheMode::Replay,
                    "off" => CacheMode::Off,
                    other => return Err(format!("unknown cache mode {other}")),
                }
            }
            other => return Err(format!("unknown flag {other}\n\n{USAGE}")),
        }
    }
    match (wiki, input, out) {
        (Some(wiki), Some(input), Some(out)) => Ok(Args {
            command,
            wiki,
            input,
            out,
            mode,
            workers,
            cache,
            cache_mode,
            config,
        }),
        _ => Err(USAGE.into()),
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

fn run(args: Vec<String>) -> Result<(), String> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    let mut a = parse(args)?;
    let model = OpenAiCompatible::deepseek_from_env(a.cache.take().map(|c| (c, a.cache_mode)))?;
    if a.command == "run" {
        let request: Request = read_json(&a.input)?;
        a.config.mode =
            Mode::parse(a.mode.as_deref().unwrap_or("coordinated")).ok_or("unknown mode")?;
        if let Some(w) = a.workers {
            a.config.workers = w;
        }
        let wiki = StagedWiki::from_dir(&a.wiki, &request.as_of)?;
        eprintln!(
            "running {} in {:?} mode with {} ...",
            request.id,
            a.config.mode,
            model.name()
        );
        let report = coordinator::run(&request, wiki, &model, &a.config)?;
        write_out(&a.out, &report, &report.staged)?;
        let total = &report.ledger.total;
        eprintln!(
            "done: {} tasks, requirements {}, {} pages changed, {} M2 findings, {} write conflicts, ${:.4}, {} tokens ({} cached), {} tool calls, {} ms",
            report.tasks.len(),
            report.requirements.iter().map(|r| format!("{}={}", r.id, r.status)).collect::<Vec<_>>().join(" "),
            report.changed_pages.len(),
            report.final_findings.len(),
            report.write_conflicts,
            report.ledger.cost_usd,
            total.tokens(),
            total.cached_prompt_tokens,
            total.tool_calls,
            report.ledger.elapsed_ms
        );
    } else {
        let batch: Batch = read_json(&a.input)?;
        let mode =
            BatchMode::parse(a.mode.as_deref().unwrap_or("coordinated")).ok_or("unknown mode")?;
        a.config.workers = a.workers.unwrap_or(batch.requests.len().max(1));
        let base: BTreeMap<String, String> =
            StagedWiki::from_dir(&a.wiki, &batch.as_of)?.all_pages()?;
        eprintln!(
            "running batch {} in {mode:?} mode with {} ...",
            batch.id,
            model.name()
        );
        let report: BatchReport = run_batch(&batch, &base, &model, &a.config, mode)?;
        write_out(&a.out, &report, &report.staged)?;
        let total = &report.ledger.total;
        eprintln!(
            "done: {} runs, {} pages changed, {} merge conflicts, {} write conflicts, {} M2 findings, ${:.4}, {} tokens ({} cached), {} tool calls, {} ms",
            report.runs.len(),
            report.changed_pages.len(),
            report.merge_conflicts.len(),
            report.write_conflicts,
            report.final_findings.len(),
            report.ledger.cost_usd,
            total.tokens(),
            total.cached_prompt_tokens,
            total.tool_calls,
            report.ledger.elapsed_ms
        );
    }
    eprintln!("report: {}", a.out.join("report.json").display());
    Ok(())
}

fn write_out<T: serde::Serialize>(
    out: &Path,
    report: &T,
    staged: &BTreeMap<String, String>,
) -> Result<(), String> {
    let dir = out.join("staged");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    fs::write(
        out.join("report.json"),
        serde_json::to_vec_pretty(report).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    for (rel, text) in staged {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::write(path, text).map_err(|e| e.to_string())?;
    }
    Ok(())
}
