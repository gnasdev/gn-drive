//! Release signing tool, used by `scripts/sign-release.mjs`. The private key
//! only ever travels through stdin and stdout pipes.
//!
//!   release_sign keygen                   seed to stdout (a pipe), public key to stderr
//!   release_sign sign VERSION FILE...     seed on stdin; writes FILE.sig
//!   release_sign verify VERSION FILE...   checks FILE.sig with the pinned keys

use std::io::{IsTerminal, Read, Write};
use std::path::Path;

use gn_drive_core::release_sig::{PUBLIC_KEYS, public_key, sign, verify};
use ring::rand::{SecureRandom, SystemRandom};

fn read(path: &str) -> Result<(String, Vec<u8>), String> {
    let name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("{path}: not a file"))?;
    let data = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    Ok((name.to_string(), data))
}

fn run(args: &[String]) -> Result<(), String> {
    match args {
        [cmd] if cmd == "keygen" => {
            if std::io::stdout().is_terminal() {
                return Err("keygen writes the private key: pipe it to the secret store".into());
            }
            let mut seed = [0u8; 32];
            SystemRandom::new()
                .fill(&mut seed)
                .map_err(|_| "no random bytes")?;
            let seed = hex::encode(seed);
            let public = public_key(&seed).ok_or("bad seed")?;
            eprintln!("public key: {public}");
            write!(std::io::stdout(), "{seed}").map_err(|e| e.to_string())
        }
        [cmd, version, files @ ..] if cmd == "sign" && !files.is_empty() => {
            let mut seed = String::new();
            std::io::stdin()
                .read_to_string(&mut seed)
                .map_err(|e| e.to_string())?;
            let public = public_key(&seed).ok_or("stdin holds no signing key")?;
            if !PUBLIC_KEYS.contains(&public.as_str()) {
                return Err("this key is not pinned in the source being released".into());
            }
            for path in files {
                let (name, data) = read(path)?;
                let signature = sign(&seed, version, &name, &data).ok_or("cannot sign")?;
                std::fs::write(format!("{path}.sig"), format!("{signature}\n"))
                    .map_err(|e| format!("{path}.sig: {e}"))?;
                println!("signed {name}");
            }
            Ok(())
        }
        [cmd, version, files @ ..] if cmd == "verify" && !files.is_empty() => {
            for path in files {
                let (name, data) = read(path)?;
                let signature = std::fs::read_to_string(format!("{path}.sig"))
                    .map_err(|e| format!("{path}.sig: {e}"))?;
                if !verify(PUBLIC_KEYS, version, &name, &data, &signature) {
                    return Err(format!("{name}: signature does not verify"));
                }
                println!("verified {name}");
            }
            Ok(())
        }
        _ => {
            Err("usage: release_sign keygen | sign VERSION FILE... | verify VERSION FILE...".into())
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(&args) {
        eprintln!("release_sign: {e}");
        std::process::exit(1);
    }
}
