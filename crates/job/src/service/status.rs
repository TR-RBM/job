use std::cell::Cell;
use std::fmt;
use std::io;
use std::process::ExitCode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Stopped,
    Failed,
    Usage,
    Panicked,
    Held,
    Unusable,
}

impl Status {
    pub fn code(self) -> u8 {
        match self {
            Status::Stopped => 0,
            Status::Usage => 2,
            Status::Panicked => 70,
            Status::Held => 75,
            Status::Unusable => 78,
            Status::Failed => 125,
        }
    }

    pub fn exit(self) -> ExitCode {
        ExitCode::from(self.code())
    }
}

#[derive(Debug)]
struct Tagged {
    status: Status,
    error: io::Error,
}

impl fmt::Display for Tagged {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(formatter)
    }
}

impl std::error::Error for Tagged {}

pub fn tagged(status: Status, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), Tagged { status, error })
}

pub fn of(error: &io::Error) -> Status {
    if let Some(tagged) = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<Tagged>())
    {
        return tagged.status;
    }
    if error.raw_os_error().is_some() {
        Status::Failed
    } else {
        Status::Unusable
    }
}

thread_local! {
    static RECOVERING: Cell<bool> = const { Cell::new(false) };
}

pub fn recovering<T>(pass: impl FnOnce() -> T) -> T {
    let before = RECOVERING.with(|flag| flag.replace(true));
    let result = pass();
    RECOVERING.with(|flag| flag.set(before));
    result
}

static HOOKED: std::sync::Once = std::sync::Once::new();

pub fn end_on_panic() {
    HOOKED.call_once(hook);
}

fn hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if RECOVERING.with(Cell::get) {
            previous(info);
            return;
        }
        let thread = std::thread::current();
        super::log::error(&super::message(
            "the service ends because its thread {thread} panicked: {panic}",
            &[
                ("thread", thread.name().unwrap_or("unnamed").to_owned()),
                ("panic", info.to_string().replace('\n', " ")),
            ],
        ));
        std::process::exit(i32::from(Status::Panicked.code()));
    }));
}
