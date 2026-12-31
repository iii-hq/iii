//! A chain of calls on more than one line. The counts of rustc are in chain.json: `no` does not call
//! `chain`, and `fails` has the error of the first `send`.
pub struct Config;

impl Config {
    fn host(&mut self) -> &mut Config {
        self
    }
    fn addr(&mut self) -> &mut Config {
        self
    }
    fn send(&mut self, fails: bool) -> Result<u8, u8> {
        if fails { Err(1) } else { Ok(2) }
    }
}

fn chain(config: &mut Config, fails: bool) -> Result<(), u8> {
    config.host()
        .addr()
        .host();
    config.host()
        .send(fails)?;
    config.send(
        fails,
    )?;
    config.addr();
    Ok(())
}

fn main() {
    let arg = std::env::args().nth(1).unwrap();
    if arg != "no" {
        let _ = chain(&mut Config, arg == "fails");
    }
}
