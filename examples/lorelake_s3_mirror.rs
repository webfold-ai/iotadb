//! Test-only S3_CHUNKS adapter. Only a local emulator with synthetic credentials.
use iotadb::s3_loop::{Client, fetch_chunk};
use std::io::{self, Write};
use std::net::SocketAddrV4;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let endpoint = args.next().ok_or("missing emulator URL")?;
    let addr: SocketAddrV4 = endpoint
        .strip_prefix("http://")
        .ok_or("local HTTP only")?
        .parse()?;
    let hash = args.next().ok_or("missing digest")?;
    if !addr.ip().is_loopback()
        || hash.len() != 64
        || !hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("expected a loopback address and lowercase chunk digest".into());
    }
    let client = Client::from_endpoint(
        &endpoint,
        "mirror",
        "test-access",
        "test-secret",
        "us-east-1",
        1,
    )?;
    io::stdout().write_all(&fetch_chunk(&client, &hash)?)?;
    Ok(())
}
