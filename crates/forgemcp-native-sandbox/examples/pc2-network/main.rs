//! PC2 acceptance only. Built explicitly as an example, never linked into the
//! production helper. Run via test-mxc-network-local.ps1 after the doctor gate.
#![forbid(unsafe_code)]

#[cfg(windows)]
mod endpoint;
#[cfg(windows)]
mod external;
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
    use std::path::Path;
    use std::{env, io, process};

    let args: Vec<_> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--external-host") if args.len() == 2 => {
            return external::run_host_controls(Path::new(&args[1]));
        }
        Some("--external-run") if matches!(args.len(), 3 | 4) => {
            if forgemcp_platform::is_process_elevated()? {
                return Err(io::Error::other(
                    "Use the PC2 acceptance script as a standard user",
                ));
            }
            let bits = u8::from_str_radix(&args[1], 2)
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
            if bits > 7 {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            return external::run_one(
                bits,
                Path::new(&args[2]),
                args.get(3).map(|p| Path::new(p.as_str())),
            );
        }
        Some("--external-parent") if args.len() == 2 => {
            let mut child = process::Command::new(env::current_exe()?)
                .args(["--external-child", &args[1]])
                .spawn()?;
            let result = external::guest(Path::new(&args[1]), "parent");
            if !child.wait()?.success() {
                return Err(io::Error::other("PC2 external child failed"));
            }
            return result;
        }
        Some("--external-child") if args.len() == 2 => {
            return external::guest(Path::new(&args[1]), "child");
        }
        _ => {}
    }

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
