//! Command-line definition.

use std::path::PathBuf;

use clap::{ArgAction, Args, Parser, Subcommand};
use zs_engine::Connections;

#[derive(Parser, Debug)]
#[command(
    name = "zipstream",
    version,
    about = "Extract archives: from a link while it downloads, or from this computer"
)]
pub struct Cli {
    /// More logging: -v info, -vv debug.
    #[arg(short, long, action = ArgAction::Count, global = true)]
    pub verbose: u8,
    #[command(subcommand)]
    pub cmd: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Extract an archive from a link or from this computer straight into a directory.
    Extract(ExtractArgs),
    /// Download one file with many connections, writing straight to its final place.
    Get(GetArgs),
    /// Show what a link or file is (container, size, entries) without extracting.
    Probe(ProbeArgs),
}

#[derive(Args, Debug)]
pub struct ExtractArgs {
    /// A link (http/https), an archive on this computer, or a folder: every archive directly
    /// inside it is extracted into its own folder under DEST.
    #[arg(value_name = "SOURCE")]
    pub source: String,
    pub dest: PathBuf,
    /// `auto` (default) adapts up to 16 connections for streamed archives (tar, gz, xz, zst);
    /// zip with ranges and `get` use 8 unless a number is given.
    #[arg(long, default_value = "auto", value_parser = parse_connections)]
    pub connections: Connections,
    #[arg(long, default_value = "4MiB", value_parser = parse_size)]
    pub block_size: u64,
    #[arg(long, default_value = "128MiB", value_parser = parse_size)]
    pub window: u64,
    /// Threads for block-parallel xz / seekable zstd decoding (default: CPUs, at most 4).
    #[arg(long)]
    pub decode_threads: Option<usize>,
    /// Disk space beyond the extracted files that may keep data so a big zstd file in a zip
    /// can continue after a restart (0 = none: it starts again).
    #[arg(long, default_value = "2GiB", value_parser = parse_size)]
    pub extra_space: u64,
    /// Download speed limit per second, for example `5MiB` (0 = no limit).
    #[arg(long, default_value = "0", value_parser = parse_size)]
    pub max_speed: u64,
    /// Start over: extract everything again, overwriting existing files with the same names.
    #[arg(long)]
    pub restart: bool,
    /// Re-hash files from an earlier run before skipping them.
    #[arg(long)]
    pub verify: bool,
    /// Flush the resume journal to disk after every entry.
    #[arg(long)]
    pub durable: bool,
    /// Do not check free disk space before starting.
    #[arg(long)]
    pub no_space_check: bool,
    /// Password for a protected zip. Anyone on this computer can see command-line arguments,
    /// so setting the `ZS_PASSWORD` environment variable instead is safer.
    #[arg(long, value_parser = parse_password)]
    pub password: Option<zs_engine::Password>,
    /// Ignore proxy environment variables (useful for local servers).
    #[arg(long)]
    pub no_proxy: bool,
}

#[derive(Args, Debug)]
pub struct GetArgs {
    pub url: String,
    /// Output file (default: the last part of the URL path).
    pub out: Option<PathBuf>,
    /// A number, or `auto` (= 8: downloads of one file do not adapt yet).
    #[arg(long, default_value = "auto", value_parser = parse_connections)]
    pub connections: Connections,
    #[arg(long, default_value = "4MiB", value_parser = parse_size)]
    pub block_size: u64,
    /// Replace an existing file and ignore an interrupted download.
    #[arg(long)]
    pub overwrite: bool,
    /// Write to `<out>.zsdl` and rename when finished.
    #[arg(long)]
    pub partial_suffix: bool,
    /// Expected CRC32 of the file, in hex.
    #[arg(long, value_parser = parse_crc)]
    pub crc32: Option<u32>,
    #[arg(long)]
    pub no_proxy: bool,
}

fn parse_connections(s: &str) -> Result<Connections, String> {
    if s.eq_ignore_ascii_case("auto") {
        return Ok(Connections::Auto);
    }
    s.parse::<usize>()
        .ok()
        .filter(|n| *n >= 1)
        .map(Connections::Fixed)
        .ok_or_else(|| format!("expected `auto` or a number of at least 1, got `{s}`"))
}

fn parse_crc(s: &str) -> Result<u32, String> {
    let t = s.trim().trim_start_matches("0x");
    u32::from_str_radix(t, 16).map_err(|_| format!("invalid CRC32 (hex expected): {s}"))
}

#[derive(Args, Debug)]
pub struct ProbeArgs {
    /// A link (http/https) or an archive on this computer.
    #[arg(value_name = "SOURCE")]
    pub source: String,
    #[arg(long)]
    pub no_proxy: bool,
}

/// Parses `4MiB`, `128M`, `1GiB`, `512KiB`, `1024` (binary units, case-insensitive).
pub fn parse_size(s: &str) -> Result<u64, String> {
    let t = s.trim();
    let split = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: u64 = num.parse().map_err(|_| format!("invalid size: {s}"))?;
    let mult: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        _ => return Err(format!("unknown size unit in: {s}")),
    };
    n.checked_mul(mult)
        .ok_or_else(|| format!("size too large: {s}"))
}

fn parse_password(s: &str) -> Result<zs_engine::Password, String> {
    Ok(zs_engine::Password::new(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("4MiB").unwrap(), 4 << 20);
        assert_eq!(parse_size("128m").unwrap(), 128 << 20);
        assert_eq!(parse_size("1GiB").unwrap(), 1 << 30);
        assert_eq!(parse_size("512 KiB").unwrap(), 512 << 10);
        assert_eq!(parse_size("1024").unwrap(), 1024);
        assert!(parse_size("MiB").is_err());
        assert!(parse_size("4XB").is_err());
        assert!(parse_size("99999999999GiB").is_err());
    }

    #[test]
    fn connections_accept_auto_or_a_number() {
        assert_eq!(parse_connections("AUTO"), Ok(Connections::Auto));
        assert_eq!(parse_connections("12"), Ok(Connections::Fixed(12)));
        assert!(parse_connections("0").is_err());
        assert!(parse_connections("x").is_err());
    }

    #[test]
    fn get_arguments() {
        let c = Cli::try_parse_from([
            "zipstream",
            "get",
            "http://x/f.bin",
            "--crc32",
            "0xDEADbeef",
        ])
        .unwrap();
        let Command::Get(a) = c.cmd else {
            panic!("get expected")
        };
        assert_eq!(a.crc32, Some(0xDEAD_BEEF));
        assert!(a.out.is_none() && !a.overwrite && !a.partial_suffix);
        assert!(Cli::try_parse_from(["zipstream", "get", "u", "--crc32", "zz"]).is_err());
    }

    #[test]
    fn clap_definition_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    #[test]
    fn defaults() {
        let c = Cli::try_parse_from(["zipstream", "extract", "http://x/a.zip", "out"]).unwrap();
        let Command::Extract(a) = c.cmd else {
            panic!("extract expected")
        };
        assert_eq!(
            (a.connections, a.block_size, a.window),
            (Connections::Auto, 4 << 20, 128 << 20)
        );
        assert!(!a.restart && !a.verify && !a.durable && !a.no_space_check);
        assert!(Cli::try_parse_from(["zipstream", "extract", "only-one-arg"]).is_err());
    }
}
