//! farwire relay: `relay [ADDR] [--data DIR]`
use std::net::TcpListener;
use std::path::PathBuf;

fn main() {
    let mut addr = "0.0.0.0:7447".to_string();
    let mut data = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--data" => data = args.next().map(PathBuf::from),
            "-h" | "--help" => {
                println!("usage: relay [ADDR] [--data DIR]\n  ADDR  listen address (default 0.0.0.0:7447)\n  DIR   keep room logs here so sessions survive restarts");
                return;
            }
            other => addr = other.to_string(),
        }
    }
    let listener = TcpListener::bind(&addr).expect("bind relay address");
    match &data {
        Some(d) => println!("farwire relay listening on {addr}, storing rooms in {}", d.display()),
        None => println!("farwire relay listening on {addr} (rooms kept in memory only)"),
    }
    farwire::net::run_relay(listener, data);
}
