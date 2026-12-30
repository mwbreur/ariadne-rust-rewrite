//! PLACEHOLDER — afe (unix); replaced by the full port of C++ src/limbo/afe.cpp.
use crate::stack_conf::StackConf;

pub fn enabled(c: &StackConf) -> bool {
    let _ = c;
    false
}
pub fn get(c: &StackConf, key: &str) -> String {
    let _ = (c, key);
    String::new()
}
pub fn host_port(c: &StackConf) -> (String, i32) {
    let _ = c;
    ("127.0.0.1".to_string(), 8888)
}
pub fn serving(s: &crate::stack::Stack, c: &StackConf) -> bool {
    let _ = (s, c);
    false
}
pub fn cmd_status(s: &crate::stack::Stack, c: &StackConf) -> i32 {
    let _ = (s, c);
    0
}
pub fn cmd_afe(a: &crate::Args) -> i32 {
    let _ = a;
    2
}