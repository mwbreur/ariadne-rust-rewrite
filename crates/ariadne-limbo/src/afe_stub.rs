//! Non-unix platforms: the AFE model is part of the unix-only stack; an honest refusal with the
//! same entry points the unix module exposes (the stack-tied ones are simply absent — nothing
//! off-unix can start a server anyway).
use crate::stack_conf::StackConf;

pub fn enabled(_c: &StackConf) -> bool {
    false
}
pub fn get(_c: &StackConf, _key: &str) -> String {
    String::new()
}
pub fn host_port(_c: &StackConf) -> (String, i32) {
    ("127.0.0.1".to_string(), 8888)
}
pub fn cmd_afe(_a: &crate::Args) -> i32 {
    eprintln!("limbo: the AFE model is not supported on this platform (unix only)");
    2
}