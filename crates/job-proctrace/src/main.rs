use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "usage:
  job-proctrace attach TREE UID   report every new process, change of program and ended process
                                  of the Jobs below the cgroup TREE, as root; processes of user
                                  UID may read the reports
  job-proctrace detach TREE       stop reporting and remove the reports, as root
  job-proctrace show TREE         print how many reports were sent and how many were lost";

fn run(args: &[String]) -> Result<String, String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let failed = |error: std::io::Error| format!("job-proctrace: {error}");
    match words.as_slice() {
        ["attach", tree, uid] => {
            let uid = uid
                .parse()
                .map_err(|_| format!("job-proctrace: `{uid}` is not a user id\n{USAGE}"))?;
            let new = job_proctrace::attach(Path::new(tree), uid).map_err(failed)?;
            Ok(if new {
                format!("reporting the processes of the Jobs below {tree}\n")
            } else {
                format!("the processes of the Jobs below {tree} are already reported\n")
            })
        }
        ["detach", tree] => {
            let was = job_proctrace::detach(Path::new(tree)).map_err(failed)?;
            Ok(if was {
                format!("no longer reporting the processes of the Jobs below {tree}\n")
            } else {
                format!("the processes of the Jobs below {tree} were not reported\n")
            })
        }
        ["show", tree] => {
            let counts = job_proctrace::counts(Path::new(tree)).map_err(failed)?;
            Ok(format!(
                "{} reports sent, {} lost\n",
                counts.sent, counts.lost
            ))
        }
        _ => Err(USAGE.to_owned()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(said) => {
            print!("{said}");
            ExitCode::SUCCESS
        }
        Err(said) => {
            eprintln!("{said}");
            ExitCode::FAILURE
        }
    }
}
