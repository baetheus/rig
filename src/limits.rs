//! Limits that can be changed with --limit or in the config file.

use anyhow::{bail, ensure, Result};

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub rounds: usize,
    pub output_bytes: usize,
    pub read_lines: usize,
    pub read_line_chars: usize,
    pub read_file_bytes: usize,
    pub list_entries: usize,
    pub search_context_lines: usize,
    pub search_line_chars: usize,
    pub url_timeout_secs: usize,
    pub connect_timeout_secs: usize,
    pub response_timeout_secs: usize,
    pub questions: usize,
    pub error_chars: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            rounds: 40,
            output_bytes: 40_000,
            read_lines: 400,
            read_line_chars: 500,
            read_file_bytes: 5_000_000,
            list_entries: 1000,
            search_context_lines: 20,
            search_line_chars: 300,
            url_timeout_secs: 30,
            connect_timeout_secs: 30,
            response_timeout_secs: 600,
            questions: 20,
            error_chars: 500,
        }
    }
}

impl Limits {
    pub fn set(&mut self, name: &str, value: u64) -> Result<()> {
        let slot = match name {
            "rounds" => &mut self.rounds,
            "output_bytes" => &mut self.output_bytes,
            "read_lines" => &mut self.read_lines,
            "read_line_chars" => &mut self.read_line_chars,
            "read_file_bytes" => &mut self.read_file_bytes,
            "list_entries" => &mut self.list_entries,
            "search_context_lines" => &mut self.search_context_lines,
            "search_line_chars" => &mut self.search_line_chars,
            "url_timeout_secs" => &mut self.url_timeout_secs,
            "connect_timeout_secs" => &mut self.connect_timeout_secs,
            "response_timeout_secs" => &mut self.response_timeout_secs,
            "questions" => &mut self.questions,
            "error_chars" => &mut self.error_chars,
            _ => bail!("unknown limit '{name}'"),
        };
        // The upper bound keeps timeouts and sizes from overflowing.
        ensure!(
            (1..=u64::from(u32::MAX)).contains(&value),
            "limit {name} must be from 1 to {}",
            u32::MAX
        );
        *slot = value as usize;
        Ok(())
    }
}
