//! One row per limit: its help, name and default.

use clap::{builder::RangedU64ValueParser, Args};
use serde::{Deserialize, Serialize};

/// The upper bound keeps timeouts and sizes from overflowing.
fn limit_parser() -> RangedU64ValueParser<usize> {
    RangedU64ValueParser::new().range(1..=u64::from(u32::MAX))
}

macro_rules! limits {
    ($($(#[doc = $help:tt])+ $name:ident = $default:tt;)*) => {
        /// The limits: the [limits] table and its flags.
        #[derive(Args, Clone, Copy, Debug, Deserialize, Serialize)]
        #[serde(default, deny_unknown_fields)]
        pub struct Limits {
            $(
                $(#[doc = $help])+
                #[arg(long, value_name = "N", default_value_t = $default, value_parser = limit_parser())]
                pub $name: usize,
            )*
        }

        impl Default for Limits {
            fn default() -> Self {
                Self { $($name: $default,)* }
            }
        }
    };
}

limits! {
    /// Tool-calling rounds before asking to continue
    rounds = 40;
    /// Output per search, read, list_tree or get_url
    output_bytes = 40_000;
    /// Lines per read
    read_lines = 400;
    /// Characters per line in read
    read_line_chars = 500;
    /// read refuses files of this size or larger
    read_file_bytes = 5_000_000;
    /// Entries per list_tree
    list_entries = 1000;
    /// Lines before or after each search match
    search_context_lines = 20;
    /// Characters per line in search
    search_line_chars = 300;
    /// get_url timeout
    url_timeout_secs = 30;
    /// API connection timeout
    connect_timeout_secs = 30;
    /// API timeout without data
    response_timeout_secs = 600;
    /// Largest API response
    response_bytes = 10_000_000;
    /// Questions per ask call
    questions = 20;
    /// Characters shown of an unrecognized API error
    error_chars = 500;
}
