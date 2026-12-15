//! Decoders: pack commands that turn a binary format into text (`docs/plugins.md`).
//!
//! A decoder writes text to its standard output, which goes to `NAME.txt` next to the file
//! through a `.partial` file, like a decompressed `.gz` (decision D13: no hidden copies). The
//! text can be viewed while it is written. The command runs with an argument list, never a
//! shell, in its pack's folder, and only once trusted (`plugin::Trust`).

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use crate::gzip::{Outcome, Progress, partial_path};
use crate::pack::{DecoderDecl, Pack, Packs};
use crate::source::Source;

/// Bytes read from the start of a file to match `magic`.
const SAMPLE: usize = 4096;
/// The end of the decoder's standard error kept for an error message.
const STDERR_TAIL: usize = 2000;
const CHUNK: usize = 1 << 20;

/// The first pack decoder for `path`, if any: packs in their order, decoders in theirs.
pub fn find<'a>(packs: &'a Packs, path: &Path) -> io::Result<Option<(&'a Pack, &'a DecoderDecl)>> {
    if !packs.packs.iter().any(|p| !p.decoders.is_empty()) {
        return Ok(None);
    }
    let source = Source::open(path)?;
    let mut sample = vec![0u8; SAMPLE];
    let n = source.read_uncached(0, &mut sample)?;
    sample.truncate(n);
    Ok(packs.packs.iter().find_map(|p| {
        p.decoders
            .iter()
            .find(|d| d.handles(path, &sample))
            .map(|d| (p, d))
    }))
}

/// Where the text goes: `capture.frames` → `capture.frames.txt`.
pub fn default_output(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".txt");
    path.with_file_name(name)
}

/// Runs `decoder` on `input`, writing its output to `output` through the partial file, with
/// the contract of [`crate::gzip::decompress`]: fails with `AlreadyExists` if `output` or the
/// partial file exists; calls `on_started` once the partial file exists; on cancel stops the
/// command and deletes the partial file; on an error (the command fails, or exits with an
/// error) leaves the partial file, so what was decoded can be seen.
pub fn run(
    decoder: &DecoderDecl,
    input: &Path,
    output: &Path,
    cancel: &AtomicBool,
    progress: &Progress,
    on_started: impl FnOnce(&Path),
) -> io::Result<Outcome> {
    let partial = partial_path(output);
    for path in [output, partial.as_path()] {
        if path.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} already exists", path.display()),
            ));
        }
    }
    let file = std::path::absolute(input)?;
    let args: Vec<String> = decoder
        .command
        .iter()
        .map(|a| a.replace("{file}", &file.to_string_lossy()))
        .collect();
    let (program, rest) = args
        .split_first()
        .ok_or_else(|| io::Error::other("the decoder has no command"))?;
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)?;
    let mut child = match Command::new(program)
        .args(rest)
        .current_dir(&decoder.dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            drop(out);
            let _ = std::fs::remove_file(&partial);
            return Err(io::Error::new(
                e.kind(),
                format!("can't start {program}: {e}"),
            ));
        }
    };
    on_started(&partial);

    let stderr = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut tail = Vec::new();
            let mut buf = [0u8; 8192];
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                tail.extend_from_slice(&buf[..n]);
                if tail.len() > 2 * STDERR_TAIL {
                    tail.drain(..tail.len() - STDERR_TAIL);
                }
            }
            tail
        })
    });
    // Read on another thread, so a cancel stops a decoder that has gone quiet.
    let (tx, chunks) = mpsc::sync_channel::<io::Result<Vec<u8>>>(4);
    if let Some(mut pipe) = child.stdout.take() {
        std::thread::spawn(move || {
            loop {
                let mut buf = vec![0u8; CHUNK];
                match pipe.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.truncate(n);
                        if tx.send(Ok(buf)).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        break;
                    }
                }
            }
        });
    }
    let mut written = 0u64;
    let failure = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            drop(out);
            std::fs::remove_file(&partial)?;
            return Ok(Outcome::Cancelled);
        }
        match chunks.recv_timeout(Duration::from_millis(50)) {
            Ok(Ok(buf)) => {
                if let Err(e) = out.write_all(&buf) {
                    break Some(e);
                }
                written += buf.len() as u64;
                progress.written.store(written, Ordering::Relaxed);
            }
            Ok(Err(e)) => break Some(e),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break None,
        }
    };
    if let Some(e) = failure {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    let status = child.wait()?;
    out.flush()?;
    drop(out);
    if !status.success() {
        let tail = stderr
            .and_then(|t| t.join().ok())
            .map(|t| String::from_utf8_lossy(&t).trim().to_string())
            .unwrap_or_default();
        let tail = match tail.char_indices().rev().nth(STDERR_TAIL) {
            Some((i, _)) => format!("…{}", &tail[i..]),
            None => tail,
        };
        let how = match status.code() {
            Some(code) => format!("exit code {code}"),
            None => status.to_string(),
        };
        let mut message = format!("{} failed ({how})", decoder.id);
        if !tail.is_empty() {
            message.push_str(": ");
            message.push_str(&tail);
        }
        return Err(io::Error::other(message));
    }
    if output.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{} appeared while decoding; the result is in {}",
                output.display(),
                partial.display()
            ),
        ));
    }
    std::fs::rename(&partial, output)?;
    Ok(Outcome::Complete { bytes: written })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn python() -> bool {
        let ok = Command::new("python3")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !ok {
            eprintln!("python3 not found; skipped");
        }
        ok
    }

    /// A pack with a decoder of "frame" files: 4 bytes of magic, then records of a 4-byte
    /// big-endian number and a byte of length-prefixed text.
    fn pack(dir: &Path, script: &str) -> Packs {
        let pack = dir.join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        std::fs::write(
            pack.join("mlog-pack.toml"),
            r#"
schema_version = 1
id = "frames"
[[decoders]]
id = "frames-text"
title = "Frame records"
extensions = ["frm"]
magic = "46 52 4d 01"
command = ["python3", "decode.py", "{file}"]
"#,
        )
        .unwrap();
        std::fs::write(pack.join("decode.py"), script).unwrap();
        let packs = Packs::discover(&[pack]);
        assert!(packs.problems.is_empty(), "{:?}", packs.problems);
        packs
    }

    const DECODE: &str = r#"
import struct, sys
data = open(sys.argv[1], "rb").read()
assert data[:4] == b"FRM\x01"
i = 4
while i < len(data):
    (n,) = struct.unpack(">I", data[i:i+4])
    k = data[i+4]
    text = data[i+5:i+5+k].decode()
    print(f"frame {n}: {text}")
    i += 5 + k
"#;

    fn frames(path: &Path, count: u32) {
        let mut bytes = b"FRM\x01".to_vec();
        for n in 0..count {
            let text = format!("payload {}", n * 7);
            bytes.extend_from_slice(&n.to_be_bytes());
            bytes.push(text.len() as u8);
            bytes.extend_from_slice(text.as_bytes());
        }
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn finds_and_runs_a_decoder() {
        if !python() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let packs = pack(dir.path(), DECODE);
        let input = dir.path().join("capture.frm");
        frames(&input, 100_000);
        // By name and magic; neither alone is enough.
        let (p, d) = find(&packs, &input).unwrap().unwrap();
        assert_eq!((p.id.as_str(), d.id.as_str()), ("frames", "frames-text"));
        let other = dir.path().join("capture.bin");
        std::fs::copy(&input, &other).unwrap();
        assert!(find(&packs, &other).unwrap().is_none());
        let wrong = dir.path().join("text.frm");
        std::fs::write(&wrong, "FRM but text").unwrap();
        assert!(find(&packs, &wrong).unwrap().is_none());

        let output = default_output(&input);
        assert!(output.ends_with("capture.frm.txt"));
        let progress = Progress::default();
        let mut started = None;
        let outcome = run(
            d,
            &input,
            &output,
            &AtomicBool::new(false),
            &progress,
            |p| started = Some(p.to_path_buf()),
        )
        .unwrap();
        assert_eq!(started, Some(partial_path(&output)));
        let text = std::fs::read_to_string(&output).unwrap();
        assert_eq!(
            outcome,
            Outcome::Complete {
                bytes: text.len() as u64
            }
        );
        assert_eq!(text.lines().count(), 100_000);
        assert_eq!(text.lines().nth(3), Some("frame 3: payload 21"));
        assert!(!partial_path(&output).exists());
        // Never over an existing file.
        let again = run(
            d,
            &input,
            &output,
            &AtomicBool::new(false),
            &progress,
            |_| {},
        );
        assert_eq!(again.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn a_failing_decoder_keeps_what_it_wrote() {
        if !python() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script =
            "import sys\nprint('frame 0: ok', flush=True)\nsys.exit('bad frame at byte 9')\n";
        let packs = pack(dir.path(), script);
        let input = dir.path().join("c.frm");
        frames(&input, 3);
        let (_, d) = find(&packs, &input).unwrap().unwrap();
        let output = default_output(&input);
        let err = run(
            d,
            &input,
            &output,
            &AtomicBool::new(false),
            &Progress::default(),
            |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("bad frame at byte 9"), "{err}");
        assert!(!output.exists());
        assert_eq!(
            std::fs::read_to_string(partial_path(&output)).unwrap(),
            "frame 0: ok\n"
        );
    }

    #[test]
    fn cancelling_stops_a_quiet_decoder() {
        if !python() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let packs = pack(dir.path(), "import time\ntime.sleep(60)\n");
        let input = dir.path().join("c.frm");
        frames(&input, 3);
        let (_, d) = find(&packs, &input).unwrap().unwrap();
        let output = default_output(&input);
        let cancel = AtomicBool::new(false);
        let started = std::time::Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(300));
                cancel.store(true, Ordering::Relaxed);
            });
            let outcome = run(d, &input, &output, &cancel, &Progress::default(), |_| {}).unwrap();
            assert_eq!(outcome, Outcome::Cancelled);
        });
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!partial_path(&output).exists());
    }

    #[test]
    fn pack_checks() {
        let dir = tempfile::tempdir().unwrap();
        let check = |decl: &str| {
            let pack = dir.path().join("p");
            std::fs::create_dir_all(&pack).unwrap();
            std::fs::write(
                pack.join("mlog-pack.toml"),
                format!("schema_version = 1\nid = \"p\"\n[[decoders]]\nid = \"d\"\ntitle = \"D\"\n{decl}"),
            )
            .unwrap();
            Pack::load(&pack).err().unwrap_or_default()
        };
        assert!(check("command = [\"x\", \"{file}\"]").contains("`extensions` or `magic`"));
        assert!(check("magic = \"4g\"\ncommand = [\"x\", \"{file}\"]").contains("isn't hex"));
        assert!(check("extensions = \"bin\"\ncommand = [\"x\"]").contains("{file}"));
        assert_eq!(
            check("extensions = \"bin\"\ncommand = [\"x\", \"{file}\"]"),
            ""
        );
    }
}
