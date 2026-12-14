mod request;
mod shadow;
mod system;

use std::ffi::CString;
use std::path::PathBuf;

use request::Request;

pub struct Options {
    pub user: String,
    pub state: PathBuf,
    pub runtime: PathBuf,
    pub cgroup: PathBuf,
    pub image: PathBuf,
    pub auth: Option<PathBuf>,
    pub program: Vec<CString>,
}

const USAGE: &str = "usage: job-broker --user NAME --state DIR --runtime DIR --cgroup DIR --image PATH [--auth PATH] -- PROGRAM [ARG...]";

fn options(arguments: &[String]) -> Result<Options, String> {
    let mut user = None;
    let mut state = None;
    let mut runtime = None;
    let mut cgroup = None;
    let mut image = None;
    let mut auth = None;
    let mut words = arguments.iter();
    while let Some(word) = words.next() {
        let mut value = || {
            words
                .next()
                .cloned()
                .ok_or_else(|| format!("{word} needs a value; {USAGE}"))
        };
        match word.as_str() {
            "--user" => user = Some(value()?),
            "--state" => state = Some(PathBuf::from(value()?)),
            "--runtime" => runtime = Some(PathBuf::from(value()?)),
            "--cgroup" => cgroup = Some(PathBuf::from(value()?)),
            "--image" => image = Some(PathBuf::from(value()?)),
            "--auth" => auth = Some(PathBuf::from(value()?)),
            "--" => break,
            other => return Err(format!("unknown argument {other}; {USAGE}")),
        }
    }
    let program = words
        .map(|word| CString::new(word.as_str()).map_err(|_| format!("a NUL byte in {word}")))
        .collect::<Result<Vec<_>, _>>()?;
    let absolute = |path: Option<PathBuf>, what: &str| {
        path.filter(|path| path.is_absolute())
            .ok_or_else(|| format!("{what} must be an absolute path; {USAGE}"))
    };
    if program.is_empty() {
        return Err(format!("no program to start; {USAGE}"));
    }
    Ok(Options {
        user: user.ok_or_else(|| format!("--user is missing; {USAGE}"))?,
        state: absolute(state, "--state")?,
        runtime: absolute(runtime, "--runtime")?,
        cgroup: absolute(cgroup, "--cgroup")?,
        image: absolute(image, "--image")?,
        auth: match auth {
            Some(path) => Some(absolute(Some(path), "--auth")?),
            None => None,
        },
        program,
    })
}

fn say(text: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "job-broker: {text}");
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let options = match options(&arguments) {
        Ok(options) => options,
        Err(message) => {
            say(&message);
            std::process::exit(2);
        }
    };
    let code = match system::run(&options) {
        Ok(code) => code,
        Err(message) => {
            say(&message);
            1
        }
    };
    std::process::exit(code);
}

pub fn answer(options: &Options, request: &Request) -> Result<String, String> {
    request.check(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split(' ').map(str::to_owned).collect()
    }

    #[test]
    fn the_options_need_absolute_paths_and_a_program() {
        let found = options(&words(
            "--user jobd --state /var/lib/job --runtime /run/job --cgroup /sys/fs/cgroup/job --image /usr/bin/job -- /usr/bin/jobd --system",
        ));
        assert!(found.is_ok_and(|o| o.user == "jobd" && o.program.len() == 2));
        assert!(
            options(&words(
                "--user jobd --state var --runtime /run/job --cgroup /c --image /i -- /p"
            ))
            .is_err()
        );
        assert!(
            options(&words(
                "--user jobd --state /s --runtime /r --cgroup /c --image /i --"
            ))
            .is_err()
        );
    }
}
