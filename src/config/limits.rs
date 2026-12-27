//! One row per limit: its help, name and default.

use clap::Args;
use serde::Deserialize;
use std::num::NonZeroU32;

macro_rules! limits {
    ($($help:literal $name:ident = $default:tt;)*) => {
        /// The resolved limits.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct Limits {
            $(
                #[doc = $help]
                pub $name: usize,
            )*
        }

        /// Optional values from clap or TOML; nonzero validation is built in.
        #[derive(Args, Clone, Copy, Default, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        pub struct LimitOverrides {
            $(
                #[doc = $help]
                #[arg(long, value_name = "N",
                    help = concat!($help, " [default: ", stringify!($default), "]"))]
                pub $name: Option<NonZeroU32>,
            )*
        }

        impl Limits {
            pub fn resolve(flags: LimitOverrides, file: LimitOverrides) -> Self {
                Self {
                    $($name: flags.$name.or(file.$name).map_or($default, |n| n.get() as usize),)*
                }
            }
        }

        impl Default for Limits {
            fn default() -> Self {
                Self { $($name: $default,)* }
            }
        }
    };
}

limits! {
    "Tool-calling rounds before asking to continue" rounds = 40;
    "Output per search, read, list_tree or get_url" output_bytes = 40000;
    "Lines per read" read_lines = 400;
    "Characters per line in read" read_line_chars = 500;
    "read and save refuse files of this size or larger" read_file_bytes = 5000000;
    "Entries per list_tree" list_entries = 1000;
    "Lines before or after each search match" search_context_lines = 20;
    "Characters per line in search" search_line_chars = 300;
    "get_url timeout" url_timeout_secs = 30;
    "API connection timeout" connect_timeout_secs = 30;
    "API timeout without data" response_timeout_secs = 600;
    "Largest API response" response_bytes = 10000000;
    "Questions per ask call" questions = 20;
    "Characters shown of an unrecognized API error" error_chars = 500;
}
