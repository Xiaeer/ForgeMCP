//! PC2 acceptance only. Built explicitly as an example, never linked into the
//! production helper. Run via test-mxc-network-local.ps1 after the doctor gate.
#![forbid(unsafe_code)]

#[cfg(windows)]
mod endpoint;
#[cfg(windows)]
mod matrix;

#[cfg(not(windows))]
fn main() {
    eprintln!("PC2 requires Windows.");
    std::process::exit(1);
}

#[cfg(windows)]
fn main() -> std::io::Result<()> {
    use std::net::{Ipv4Addr, UdpSocket};
    use std::{env, io, process};

    let args: Vec<_> = env::args().skip(1).collect();
    let [role, address] = args.as_slice() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let ip = address.parse::<Ipv4Addr>().map_err(io::Error::other)?;
    if ip != Ipv4Addr::LOCALHOST
        && (ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() || ip.is_loopback())
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    match role.as_str() {
        "--matrix" if !forgemcp_platform::is_process_elevated()? => {
            // Check the local address once on the host. Inside MXC each
            // transport records its own bind errors independently.
            UdpSocket::bind((ip, 0))?;
            matrix::run(ip)
        }
        "--parent" => {
            let mut child = process::Command::new(env::current_exe()?)
                .args(["--child", address])
                .spawn()?;
            let result = matrix::guest(ip, "parent");
            if !child.wait()?.success() {
                return Err(io::Error::other("PC2 child failed"));
            }
            result
        }
        "--child" => matrix::guest(ip, "child"),
        "--fail" => process::exit(23),
        _ => Err(io::Error::other(
            "Use the PC2 acceptance script as a standard user",
        )),
    }
}
