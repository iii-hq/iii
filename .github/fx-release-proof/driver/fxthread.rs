// fxthread: start one thread and join it, then exit 0. build.sh builds it static for
// <arch>-unknown-linux-musl, so the thread comes from musl's pthread_create (clone with
// CLONE_DETACHED). fxproof::thread runs it in the sealed worker (case C4).
fn main() {
    let joined = std::thread::spawn(|| 7u8).join();
    std::process::exit(if matches!(joined, Ok(7)) { 0 } else { 1 });
}
