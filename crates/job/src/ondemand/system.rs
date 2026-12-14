use std::process::ExitCode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    Reboot,
    Poweroff,
    Halt,
}

impl Ending {
    fn read(word: &str) -> Option<Ending> {
        match word {
            "reboot" => Some(Ending::Reboot),
            "poweroff" => Some(Ending::Poweroff),
            "halt" => Some(Ending::Halt),
            _ => None,
        }
    }

    pub fn signal(self) -> libc::c_int {
        match self {
            Ending::Reboot => libc::SIGINT,
            Ending::Poweroff => libc::SIGPWR,
            Ending::Halt => libc::SIGUSR1,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Ending::Reboot => "reboot",
            Ending::Poweroff => "poweroff",
            Ending::Halt => "halt",
        }
    }
}

const INIT_NAME: &str = "job-init";

fn process_one_is_job_init() -> bool {
    std::fs::read_to_string("/proc/1/comm").is_ok_and(|name| name.starts_with(INIT_NAME))
}

pub fn command(rest: &[String]) -> Result<ExitCode, String> {
    let usage = "usage: job system reboot|poweroff|halt [--dry-run]";
    let dry_run = rest.iter().any(|word| word == "--dry-run");
    let words: Vec<&String> = rest.iter().filter(|word| *word != "--dry-run").collect();
    let ending = match words.as_slice() {
        [word] => Ending::read(word).ok_or_else(|| usage.to_owned())?,
        _ => return Err(usage.to_owned()),
    };
    if !process_one_is_job_init() {
        let name = std::fs::read_to_string("/proc/1/comm").unwrap_or_default();
        return Err(format!(
            "process 1 is {}, not {INIT_NAME}; job system only asks job-init, so use the system's own {} command",
            name.trim_end(),
            ending.name()
        ));
    }
    if unsafe { libc::geteuid() } != 0 {
        return Err(format!(
            "only root may ask job-init for a {}",
            ending.name()
        ));
    }
    if dry_run {
        println!(
            "would ask job-init (process 1) for a {}: jobd ends running Jobs with their grace, job-init stops every process, unmounts and {}",
            ending.name(),
            ending.name()
        );
        return Ok(ExitCode::SUCCESS);
    }
    if unsafe { libc::kill(1, ending.signal()) } != 0 {
        return Err(format!(
            "job-init did not take the request: {}",
            std::io::Error::last_os_error()
        ));
    }
    println!(
        "asked job-init (process 1) for a {}: jobd ends running Jobs with their grace, then job-init stops every process, unmounts and {}",
        ending.name(),
        ending.name()
    );
    Ok(ExitCode::SUCCESS)
}
