use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "usage:
  job-netcount attach TREE UID   count the network traffic of the Jobs below the cgroup TREE, as root;
                                 processes of user UID may read the counts
  job-netcount detach TREE       stop counting and remove the counts, as root
  job-netcount show TREE         print the counts of every Job below TREE";

fn show(tree: &Path) -> std::io::Result<()> {
    let counts = job_netcount::Counts::open(tree)?;
    let mut jobs: Vec<_> = std::fs::read_dir(tree.join("jobs"))?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .collect();
    jobs.sort_by_key(|entry| entry.file_name());
    let mut out = std::io::stdout().lock();
    for job in jobs {
        let traffic = counts.of(&job.path())?;
        let written = writeln!(
            out,
            "{}: received {} bytes in {} packets, sent {} bytes in {} packets",
            job.file_name().to_string_lossy(),
            traffic.received_bytes,
            traffic.received_packets,
            traffic.sent_bytes,
            traffic.sent_packets
        );
        match written {
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
            other => other?,
        }
    }
    Ok(())
}

fn run(args: &[String]) -> Result<String, String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let failed = |error: std::io::Error| format!("job-netcount: {error}");
    match words.as_slice() {
        ["attach", tree, uid] => {
            let uid = uid
                .parse()
                .map_err(|_| format!("job-netcount: `{uid}` is not a user id\n{USAGE}"))?;
            let new = job_netcount::attach(Path::new(tree), uid).map_err(failed)?;
            Ok(if new {
                format!("counting the Jobs below {tree}\n")
            } else {
                format!("the Jobs below {tree} are already counted\n")
            })
        }
        ["detach", tree] => {
            let was = job_netcount::detach(Path::new(tree)).map_err(failed)?;
            Ok(if was {
                format!("no longer counting the Jobs below {tree}\n")
            } else {
                format!("the Jobs below {tree} were not counted\n")
            })
        }
        ["show", tree] => show(Path::new(tree))
            .map(|()| String::new())
            .map_err(failed),
        _ => Err(USAGE.to_owned()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(said) => {
            if !said.is_empty() {
                print!("{said}");
            }
            ExitCode::SUCCESS
        }
        Err(said) => {
            eprintln!("{said}");
            ExitCode::FAILURE
        }
    }
}
