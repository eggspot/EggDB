//! Where `.output`, `.once` and `.testcase` send what the shell prints: a file, a program's
//! input, or memory.

use std::cell::RefCell;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;

enum Target {
    File(BufWriter<File>),
    Program(Child),
    Memory(Rc<RefCell<Vec<u8>>>),
    Nowhere,
}

/// What takes the shell's output in place of its standard output.
pub(super) struct Redirect {
    target: Target,
    pub(super) name: String,
    pub(super) once: bool,
    opened_after: Option<PathBuf>,
}

/// `line` as a command for the machine's shell.
pub(super) fn shell_command(line: &str) -> Command {
    if cfg!(windows) {
        let mut command = Command::new("cmd");
        command.arg("/C").arg(line);
        command
    } else {
        let mut command = Command::new("sh");
        command.arg("-c").arg(line);
        command
    }
}

fn opener(path: &std::path::Path) -> Command {
    if cfg!(windows) {
        let mut command = Command::new("cmd");
        command.args(["/C", "start", ""]).arg(path);
        command
    } else {
        let program = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let mut command = Command::new(program);
        command.arg(path);
        command
    }
}

impl Redirect {
    /// Sends output to `name`: a file, replaced when it is there, `|program`, or `off`.
    pub(super) fn to(name: &str, once: bool) -> Result<Self, String> {
        let target = if name == "off" {
            Target::Nowhere
        } else if let Some(line) = name.strip_prefix('|') {
            Target::Program(
                shell_command(line)
                    .stdin(Stdio::piped())
                    .spawn()
                    .map_err(|error| format!("cannot run \"{line}\": {error}"))?,
            )
        } else {
            Target::File(BufWriter::new(File::create(name).map_err(|error| {
                format!("cannot open \"{name}\" for writing: {error}")
            })?))
        };
        Ok(Self {
            target,
            name: name.to_owned(),
            once,
            opened_after: None,
        })
    }

    /// Sends the next results to a new file of this kind, which its program opens afterwards.
    pub(super) fn to_a_program(extension: &str) -> Result<Self, String> {
        let place = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        let path =
            std::env::temp_dir().join(format!("eggdb-{}-{place}.{extension}", std::process::id()));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
        Ok(Self {
            target: Target::File(BufWriter::new(file)),
            name: path.display().to_string(),
            once: true,
            opened_after: Some(path),
        })
    }

    /// Keeps the output in memory, where the second value reads it.
    pub(super) fn to_memory(name: &str) -> (Self, Rc<RefCell<Vec<u8>>>) {
        let kept = Rc::new(RefCell::new(Vec::new()));
        let redirect = Self {
            target: Target::Memory(Rc::clone(&kept)),
            name: name.to_owned(),
            once: false,
            opened_after: None,
        };
        (redirect, kept)
    }
}

impl Write for Redirect {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match &mut self.target {
            Target::File(file) => file.write(bytes),
            Target::Program(program) => match &mut program.stdin {
                Some(input) => input.write(bytes),
                None => Ok(bytes.len()),
            },
            Target::Memory(kept) => kept.borrow_mut().write(bytes),
            Target::Nowhere => Ok(bytes.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.target {
            Target::File(file) => file.flush(),
            Target::Program(program) => program.stdin.as_mut().map_or(Ok(()), Write::flush),
            Target::Memory(_) | Target::Nowhere => Ok(()),
        }
    }
}

impl Drop for Redirect {
    fn drop(&mut self) {
        let _ = self.flush();
        if let Target::Program(program) = &mut self.target {
            drop(program.stdin.take());
            let _ = program.wait();
        }
        if let Some(path) = &self.opened_after {
            let _ = opener(path).spawn();
        }
    }
}
