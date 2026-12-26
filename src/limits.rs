//! Limits that can be changed with --limit or in the config file.

use anyhow::{bail, ensure, Result};

/// Declares each limit once, with its default and description.
macro_rules! limits {
    ($($name:ident = $default:literal, $help:literal;)*) => {
        #[derive(Clone, Copy, Debug)]
        pub struct Limits {
            $(pub $name: usize,)*
        }

        impl Default for Limits {
            fn default() -> Self {
                Self { $($name: $default,)* }
            }
        }

        impl Limits {
            /// The name, default and description of every limit.
            pub const TABLE: &'static [(&'static str, usize, &'static str)] =
                &[$((stringify!($name), $default, $help),)*];

            fn slot(&mut self, name: &str) -> Option<&mut usize> {
                match name {
                    $(stringify!($name) => Some(&mut self.$name),)*
                    _ => None,
                }
            }
        }
    };
}

limits! {
    rounds = 40, "Tool-calling rounds before asking to continue";
    output_bytes = 40_000, "Output per search, read, list_tree or get_url";
    read_lines = 400, "Lines per read";
    read_line_chars = 500, "Characters per line in read";
    read_file_bytes = 5_000_000, "read refuses files of this size or larger";
    list_entries = 1000, "Entries per list_tree";
    search_context_lines = 20, "Lines before or after each search match";
    search_line_chars = 300, "Characters per line in search";
    url_timeout_secs = 30, "get_url timeout";
    connect_timeout_secs = 30, "API connection timeout";
    response_timeout_secs = 600, "API timeout without data";
    questions = 20, "Questions per clarify call";
    error_chars = 500, "Characters shown of an unrecognized API error";
}

impl Limits {
    pub fn set(&mut self, name: &str, value: u64) -> Result<()> {
        let Some(slot) = self.slot(name) else {
            bail!("unknown limit '{name}'");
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
