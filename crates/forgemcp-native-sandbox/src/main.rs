#![cfg_attr(not(windows), allow(dead_code))]

#[cfg(windows)]
use windows_sys::Win32::System::Diagnostics::Debug::{
    SetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX,
};

#[cfg(windows)]
mod mxc_runtime;

#[cfg(windows)]
fn real_main() -> Result<(), String> {
    unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    }
    let arguments = std::env::args().collect::<Vec<_>>();
    if arguments.len() == 2 && arguments[1] == "--serve-mxc" {
        return mxc_runtime::serve();
    }
    Err("usage: forgemcp-native-sandbox --serve-mxc".into())
}

#[cfg(not(windows))]
fn real_main() -> Result<(), String> {
    Err("the ForgeMCP native sandbox helper is Windows-only".into())
}

fn main() {
    if let Err(error) = real_main() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
