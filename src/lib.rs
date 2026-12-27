pub mod attribute;
pub mod cli;
pub mod discovery;
pub mod doctor;
pub mod gc;
pub mod report;
pub mod sizing;
pub mod style;
pub mod uvcmd;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
