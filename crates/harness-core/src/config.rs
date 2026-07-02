#[derive(Clone, Debug)]
pub struct Limits {
    pub max_depth: usize,
    pub max_live: usize,
    pub max_turns: u32,
    pub max_tokens: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self { max_depth: 8, max_live: 256, max_turns: 64, max_tokens: 5_000_000 }
    }
}

#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    pub max_tool_concurrency: usize,
    pub inbox_capacity: usize,
    pub limits: Limits,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self { max_tool_concurrency: 16, inbox_capacity: 64, limits: Limits::default() }
    }
}
