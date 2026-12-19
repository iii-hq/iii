use std::sync::Mutex;

static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub fn record(name: &str, value: u32) {
    SEEN.lock().unwrap().push(format!("{name} {value}"));
}
