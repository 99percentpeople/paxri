use anyhow::{Result, bail};
use paxri_args::CopyArgs;
use std::{
    io::{IsTerminal, Write},
    path::Path,
    time::{Duration, Instant},
};
use paxri_control::files::{Copy, Options, Progress, Stage};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Operand<'a> {
    Local(&'a str),
    Remote(&'a str, &'a str),
}

impl<'a> Operand<'a> {
    fn parse(s: &'a str) -> Self {
        if let Some((prefix, path)) = s.split_once(':')
            && !prefix.is_empty()
            && !prefix.contains(['/', '\\'])
            && !(cfg!(windows)
                && prefix.len() == 1
                && prefix.as_bytes()[0].is_ascii_alphabetic()
                && path.starts_with(['/', '\\']))
        {
            Self::Remote(prefix, path)
        } else {
            Self::Local(s)
        }
    }
}

pub async fn run(args: CopyArgs, ipc: &paxri_control::Endpoint) -> Result<u32> {
    let sources = &args.sources;
    let dest = Operand::parse(&args.destination);
    let opts = Options {
        recursive: args.recursive,
        no_clobber: args.no_clobber,
        preserve: args.preserve,
    };
    let mut planned = Vec::with_capacity(sources.len());
    for source in sources {
        match (Operand::parse(source), dest) {
            (Operand::Local(source), Operand::Remote(peer, destination)) => planned.push((
                peer,
                Copy::Upload {
                    source: Path::new(source),
                    destination,
                },
            )),
            (Operand::Remote(peer, source), Operand::Local(destination)) => planned.push((
                peer,
                Copy::Download {
                    source,
                    destination: Path::new(destination),
                },
            )),
            _ => bail!("Each copy needs one local path and one PEER:PATH"),
        }
    }
    let require_directory = sources.len() > 1;
    let interactive = !args.quiet && std::io::stderr().is_terminal();
    let mut last_update: Option<Instant> = None;
    let mut width: usize = 0;
    let mut report = |p: Progress<'_>| {
        if interactive
            && (p.stage != Stage::Copying
                || last_update.is_none_or(|t| t.elapsed() >= Duration::from_millis(100)))
        {
            let label = p.label();
            let len = label.chars().count();
            eprint!("\r{label}{}", " ".repeat(width.saturating_sub(len)));
            let _ = std::io::stderr().flush();
            if p.stage == Stage::Copying {
                width = len;
                last_update = Some(Instant::now());
            } else {
                eprintln!();
                width = 0;
                last_update = None;
            }
        } else if !interactive && args.verbose && p.stage != Stage::Copying {
            eprintln!("{}", p.label());
        }
    };
    let run = async {
        for (peer, copy) in planned {
            paxri_control::copy_files(ipc, peer, copy, opts, require_directory, &mut report)
                .await?;
        }
        Ok(0)
    };
    let result = tokio::select! {
        result = run => result,
        signal = tokio::signal::ctrl_c() => { signal?; Ok(130) }
    };
    if width > 0 {
        eprintln!();
    }
    result
}
