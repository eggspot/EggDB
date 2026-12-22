use super::{Access, Session};
use crate::cli::args::Format;
use crate::cli::failure::{Exit, Failure, code_for_error};
use crate::cli::render;
use crate::cli::reports::{self, Copied};
use eggdb::{Error, ErrorKind};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use eggdb_platform::time::Instant;
use std::time::Duration;

const PROGRESS_EVERY: Duration = Duration::from_millis(250);

const BACKUP_STAGING_SUFFIX: &str = ".backing-up";
const WRITER_HOLDS_THE_FILE: &str = "  to copy a file while a program writes to it, use backup <copy> inside eggdb shell, or Database::backup_to in the program.";

impl Session<'_> {
    pub(super) fn backup(&mut self) -> Result<Exit, Failure> {
        let copy = self.request.copy.clone().unwrap_or_default();
        let copy_display = copy.display().to_string();
        let copy_shown = render::text(copy_display.as_bytes());
        if let Some(url) = copy
            .to_str()
            .filter(|text| text.starts_with(super::archive::BUCKET_SCHEME))
        {
            return self.backup_into_bucket(url);
        }
        if self.request.lock_days.is_some() && !copy.is_dir() && !self.request.file.is_dir() {
            return Err(Failure::usage(
                "--lock-days locks archived copies: give an archive directory or an s3:// archive",
                Some(crate::cli::args::CommandName::Backup),
            ));
        }
        if self.request.file.is_dir() {
            if !copy.is_dir() {
                return Err(Failure::usage(
                    "backing up a directory of databases needs an archive directory as its copy",
                    Some(crate::cli::args::CommandName::Backup),
                ));
            }
            return self.backup_served_directory(&copy);
        }
        if copy.is_dir() {
            return self.backup_into_directory(&copy);
        }
        if self.request.differential || self.request.keep_copies.is_some() || self.request.keep_days.is_some() || self.request.backup_key.is_some() {
            return Err(Failure::usage(
                "--differential and --backup-key-file archive into a directory, and --keep and --keep-days prune a directory or an s3:// archive; give one as the copy",
                Some(crate::cli::args::CommandName::Backup),
            ));
        }
        self.refuse_backup_destination(&copy, &copy_shown)?;
        if self.request.clone_copy {
            if self.request.for_release.is_some() {
                return Err(Failure::usage(
                    "--clone copies the file's pages as they are; --for-release needs the entry-by-entry copy",
                    Some(crate::cli::args::CommandName::Backup),
                ));
            }
            return self.clone_into(&copy, &copy_shown);
        }
        let started = Instant::now();
        let db = match self.open_shared_or(Access::ReadOnly) {
            Ok(db) => db,
            Err(error) if error.kind() == ErrorKind::Locked => {
                let failure = self.open_failure(&error, Access::ReadOnly);
                return Err(with_writer_hint(failure));
            }
            Err(error) => return Err(self.open_failure(&error, Access::ReadOnly)),
        };
        if let Some((major, minor)) = self.request.for_release {
            db.check_copy_for_release(major, minor)
                .map_err(|error| engine_failure(&error))?;
        }
        let show_progress = self.format != Format::Json && std::io::IsTerminal::is_terminal(&std::io::stderr());
        let mut last_shown = Instant::now();
        let report = db
            .backup_to_reporting(&copy, &mut |done, total| {
                if show_progress && (last_shown.elapsed() >= PROGRESS_EVERY || done == total) {
                    last_shown = Instant::now();
                    let percent = (done * 100).checked_div(total).unwrap_or(100);
                    eprint!("\rcopying {percent}% ({} of {} entries)", render::count(done), render::count(total));
                }
            })
            .map_err(|error| engine_failure(&error));
        if show_progress {
            eprint!("\r{:70}\r", "");
        }
        let report = report?;
        let page_size = db.page_size();
        drop(db);
        let elapsed = started.elapsed();
        match self.format {
            Format::Json => {
                let copied = Copied {
                    file: &self.file_display,
                    copy: &copy_display,
                    page_size,
                    elapsed,
                };
                self.out.text(&reports::backup_json(&copied, &report));
            }
            _ => {
                let copied = Copied {
                    file: &self.file,
                    copy: &copy_shown,
                    page_size,
                    elapsed,
                };
                reports::backup_text(&mut self.out, &copied, &report);
            }
        }
        Ok(Exit::Done)
    }

    fn clone_into(&mut self, copy: &Path, copy_shown: &str) -> Result<Exit, Failure> {
        let db = match self.open_shared_or(Access::ReadOnly) {
            Ok(db) => db,
            Err(error) => return Err(self.open_failure(&error, Access::ReadOnly)),
        };
        let report = db.clone_to(copy).map_err(|error| engine_failure(&error))?;
        drop(db);
        match self.format {
            Format::Json => self.out.text(
                &crate::cli::render::JsonObject::new()
                    .string("file", &self.file_display)
                    .string("clone", &copy.display().to_string())
                    .number("stamp", report.stamp.bits())
                    .boolean("instant", report.instant)
                    .line(),
            ),
            _ => self.out.text(&format!(
                "{} {} into {copy_shown}{}\n",
                if report.instant { "cloned" } else { "copied" },
                self.file,
                if report.instant { ", copy-on-write" } else { " (this file system makes no copy-on-write clones)" }
            )),
        }
        Ok(Exit::Done)
    }

    fn refuse_backup_destination(&self, copy: &Path, copy_shown: &str) -> Result<(), Failure> {
        let file = &self.file;
        if copy == self.request.file.as_path() || is_same_file(&self.request.file, copy) {
            return Err(Failure::database(
                format!("cannot back up {file} to itself. Give the copy another name."),
                Exit::DatabaseError,
            ));
        }
        if std::fs::symlink_metadata(copy).is_ok() {
            return Err(Failure::coded(
                "already_exists",
                format!(
                    "cannot back up {file} to {copy_shown}: {copy_shown} already exists; eggdb backup never replaces a file. Choose another name, or remove it first."
                ),
                Exit::DatabaseError,
            ));
        }
        if std::fs::symlink_metadata(staging_path(copy)).is_ok() {
            return Err(Failure::coded(
                "already_exists",
                format!(
                    "cannot back up {file} to {copy_shown}: {copy_shown}{BACKUP_STAGING_SUFFIX} exists, left by a backup that did not finish or one still running. Remove it and back up again."
                ),
                Exit::DatabaseError,
            ));
        }
        if let Some(directory) = copy
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            && !directory.is_dir()
        {
            let directory = render::text(directory.display().to_string().as_bytes());
            return Err(Failure::Database {
                message: format!(
                    "cannot back up {file} to {copy_shown}: the directory {directory} does not exist. Create it first."
                ),
                try_command: Some(format!("mkdir {directory}")),
                exit: Exit::DatabaseError,
                code: "not_found",
            });
        }
        Ok(())
    }
}

pub(super) fn engine_failure(error: &Error) -> Failure {
    Failure::coded(
        code_for_error(error.kind()),
        error.to_string(),
        Exit::for_error(error.kind()),
    )
}

fn with_writer_hint(failure: Failure) -> Failure {
    match failure {
        Failure::Database {
            message,
            try_command,
            exit,
            code,
        } => Failure::Database {
            message: format!("{message}\n{WRITER_HOLDS_THE_FILE}"),
            try_command,
            exit,
            code,
        },
        failure => failure,
    }
}

fn staging_path(copy: &Path) -> PathBuf {
    let mut name = OsString::from(copy.as_os_str());
    name.push(BACKUP_STAGING_SUFFIX);
    PathBuf::from(name)
}

fn is_same_file(file: &Path, copy: &Path) -> bool {
    match (std::fs::canonicalize(file), std::fs::canonicalize(copy)) {
        (Ok(file), Ok(copy)) => file == copy,
        _ => false,
    }
}
