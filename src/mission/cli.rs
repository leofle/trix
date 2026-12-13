use super::*;
use std::io::Read;

const HELP: &str = r#"Trix Missions · manage a running workspace's missions

  trix mission start "goal" [--agent codex] [--budget 15] [--parallel 2] [--file plan.toml]
  trix mission ls [--json]
  trix mission show ID [--json]
  trix mission approve ID
  trix mission pause ID | resume ID | cancel ID
  trix mission budget ID USD
  trix mission retry ID TASK
  trix mission export ID > plan.toml

Start prints a mission ID. A planner proposes tasks unless you supply a TOML
workflow. Review and approve the plan before workers start. Each task gets
a fresh Git worktree. Budget and pause stop new launches only. Cancel leaves
existing panes and branches available to inspect. Use -s NAME for a project.

Plan format (add a final task that brings all branches together):
  [[task]]
  id = "build"
  prompt = "Implement the goal and add tests"

  [[task]]
  id = "review"
  prompt = "Review the implementation and run tests"
  after = ["build"]
  agent = "codex"

Assigned agents submit a plan with trix mission plan ID < plan.toml, or
report with trix mission done ID TASK "summary" or fail ID TASK "reason".
"#;

fn parse(args: &[String]) -> Result<Op, String> {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["start", goal, options @ ..] => {
            let (mut agent, mut budget, mut parallel, mut workflow) = (default_agent(), 15.0, 2, None);
            for pair in options.chunks(2) {
                match pair {
                    ["--agent", value] => agent = value.to_string(),
                    ["--budget", value] => budget = value.parse().map_err(|_| "expected a dollar amount")?,
                    ["--parallel", value] => parallel = value.parse().map_err(|_| "expected a number of workers")?,
                    ["--file", file] => workflow = Some(read_plan(std::fs::File::open(file).map_err(|e| format!("{file}: {e}"))?)?),
                    _ => return Err(format!("invalid option or missing value: {}", pair[0])),
                }
            }
            valid_budget(budget)?;
            Ok(Op::Start { goal: goal.to_string(), agent, budget, parallel, cwd: std::env::current_dir().map_err(|e| e.to_string())?, workflow })
        }
        ["ls"] | ["ls", "--json"] => Ok(Op::List(args.len() == 2)),
        ["show", id] | ["show", id, "--json"] => Ok(Op::Show(id.to_string(), args.len() == 3)),
        ["export", id] => Ok(Op::Export(id.to_string())),
        ["approve", id] => Ok(Op::Approve(id.to_string())),
        ["pause", id] => Ok(Op::Pause(id.to_string())),
        ["resume", id] => Ok(Op::Resume(id.to_string())),
        ["cancel", id] => Ok(Op::Cancel(id.to_string())),
        ["budget", id, usd] => {
            let amount = usd.parse().map_err(|_| "expected a dollar amount")?;
            valid_budget(amount)?;
            Ok(Op::Budget(id.to_string(), amount))
        }
        ["retry", id, key] => Ok(Op::Retry(id.to_string(), key.to_string())),
        ["plan", id] => Ok(Op::Plan(id.to_string(), read_plan(std::io::stdin())?)),
        ["done", id, key, text] => Ok(Op::Done(id.to_string(), key.to_string(), text.to_string())),
        ["fail", id, key, text] => Ok(Op::Fail(id.to_string(), key.to_string(), text.to_string())),
        _ => Err("invalid mission command, see trix mission --help".into()),
    }
}

fn read_plan(input: impl Read) -> Result<String, String> {
    let mut text = String::new();
    input.take(65537).read_to_string(&mut text).map_err(|e| e.to_string())?;
    if text.len() > 65536 {
        return Err("plan exceeds 64 KiB".into());
    }
    Ok(text)
}

pub fn run(args: &[String]) -> i32 {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print!("{HELP}");
        return 0;
    }
    match parse(args) {
        Ok(op) => control::run(control::Request::Mission(op)),
        Err(e) => {
            eprintln!("trix: {e}");
            2
        }
    }
}
