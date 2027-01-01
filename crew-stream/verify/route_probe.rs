//! The wheel drives this same property when compiling the native engine is too expensive.
mod property;
use std::io::{self, BufRead, Write};
fn main() -> io::Result<()> {
    for line in io::stdin().lock().lines() {
        let line = line?;
        let mut values = line.split_whitespace().map(|s| s.parse::<u8>().unwrap());
        let log = values.next().unwrap();
        let migrate = values.next().unwrap() != 0;
        let keys = values.collect();
        let ok = std::panic::catch_unwind(|| property::check(keys, log, migrate)).is_ok();
        println!("{}", if ok { "ok" } else { "failed" });
        io::stdout().flush()?;
    }
    Ok(())
}
