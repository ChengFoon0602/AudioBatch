//! Cache isolation between file names that differ only outside valid UTF-8.

use std::ffi::OsString;
use std::fs::{self, FileTimes};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStringExt;
#[cfg(target_os = "windows")]
use std::os::windows::ffi::OsStringExt;

use rusqlite::Connection;
use tempfile::TempDir;

use crate::record::{AnalysisRecord, file_identity};
use crate::tags::SeratoOverviewState;
use crate::test_helpers::{analyze, temporary_cache, temporary_cache_path};

/// The file name that `to_string_lossy` produces for the non UTF-8 name as well.
const REPLACEMENT_NAME: &str = "take_\u{fffd}.wav";

/// Builds a file name with one UTF-16 code unit that `to_string_lossy` replaces with U+FFFD.
#[cfg(target_os = "windows")]
fn non_lossless_name() -> OsString {
    let mut name = OsString::from("take_");
    name.push(OsString::from_wide(&[0xDC80]));
    name.push(".wav");
    name
}

/// Builds a file name with one byte sequence that `to_string_lossy` replaces with U+FFFD.
#[cfg(target_os = "macos")]
fn non_lossless_name() -> OsString {
    let mut bytes = b"take_".to_vec();
    bytes.push(0x80);
    bytes.extend_from_slice(b".wav");
    OsString::from_vec(bytes)
}

/// Writes two different audio files into the directory whose lossy UTF-8 names and file identities match.
///
/// Returns `(non_lossless, lossless)` and asserts the files really collide under `to_string_lossy`.
fn colliding_audio_files(directory: &TempDir) -> (PathBuf, PathBuf) {
    let non_lossless = directory.path().join(non_lossless_name());
    let lossless = directory.path().join(REPLACEMENT_NAME);
    let fixture = test_fixtures::fixture("sine_mono_24000_16.wav");
    fs::copy(&fixture, &non_lossless).expect("non UTF-8 fixture copy");
    fs::copy(&fixture, &lossless).expect("replacement character fixture copy");
    let times = FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    for path in [&non_lossless, &lossless] {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|file| file.set_times(times))
            .expect("shared modification time");
    }
    assert_eq!(non_lossless.to_string_lossy(), lossless.to_string_lossy());
    assert_ne!(non_lossless, lossless);
    assert_ne!(fs::canonicalize(&non_lossless).ok(), fs::canonicalize(&lossless).ok());
    assert_eq!(
        file_identity(&non_lossless),
        file_identity(&lossless),
        "both files share size and modification time"
    );
    (non_lossless, lossless)
}

/// Counts the rows in one cache table of the temporary database.
fn row_count(directory: &TempDir, table: &str) -> i64 {
    Connection::open(temporary_cache_path(directory))
        .expect("independent connection")
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0))
        .expect("row count")
}

/// A non UTF-8 path reads nothing from the row of a lossy-colliding file.
#[test]
fn a_non_lossless_read_never_returns_another_files_cached_row() {
    let directory = TempDir::new().expect("temporary directory");
    let cache = temporary_cache(&directory);
    let (non_lossless, lossless) = colliding_audio_files(&directory);
    let record = analyze(&lossless);
    assert!(record.is_ready(), "{}", record.error_message);
    cache.store_analysis(&record).expect("initial measurements");
    assert!(cache.store_custom_gain(&lossless, Some(2.5)).expect("gain edit"));

    assert!(cache.get_analysis(&non_lossless).is_none());
    let identity = file_identity(&non_lossless).expect("identity");
    assert_eq!(
        cache.get_custom_gain(&non_lossless, identity.file_size, identity.modified_time_ms),
        None
    );
}

/// A gain edit for a path without its own cached row never updates a row stored under its lossy name.
#[test]
fn a_non_lossless_gain_edit_never_writes_another_files_cached_row() {
    let directory = TempDir::new().expect("temporary directory");
    let cache = temporary_cache(&directory);
    let (non_lossless, lossless) = colliding_audio_files(&directory);
    let record = analyze(&lossless);
    cache.store_analysis(&record).expect("initial measurements");
    let non_lossless_record = AnalysisRecord {
        path: non_lossless.clone(),
        ..record.clone()
    };

    assert!(!cache.store_custom_gain(&non_lossless, Some(-3.0)).expect("gain edit"));
    assert!(
        !cache
            .store_custom_gain_for_record(&non_lossless_record, Some(-4.0))
            .expect("record gain edit")
    );
    assert_eq!(
        cache.get_custom_gain(&lossless, record.file_size, record.modified_time_ms),
        None
    );
    assert!(
        cache
            .get_analysis(&lossless)
            .expect("lossless row kept")
            .custom_gain_db
            .is_none()
    );
}

/// Storing or removing a non UTF-8 path leaves every row of a lossy-colliding file untouched.
#[test]
fn non_lossless_store_and_removal_never_touch_another_files_row() {
    let directory = TempDir::new().expect("temporary directory");
    let cache = temporary_cache(&directory);
    let (non_lossless, lossless) = colliding_audio_files(&directory);
    let lossless_record = analyze(&lossless);
    cache.store_analysis(&lossless_record).expect("lossless measurements");
    let non_lossless_record = AnalysisRecord {
        path: non_lossless.clone(),
        ..lossless_record
    };

    cache.store_analysis(&non_lossless_record).expect("non lossless store");
    assert_eq!(row_count(&directory, "file_analysis"), 1);
    assert!(cache.get_analysis(&non_lossless).is_none());

    assert!(!cache.remove_analysis(&non_lossless).expect("remove"));
    assert!(
        !cache
            .remove_analysis_for_record(&non_lossless_record)
            .expect("record remove")
    );
    cache
        .remove_analyses(std::slice::from_ref(&non_lossless))
        .expect("batch remove");
    assert!(cache.get_analysis(&lossless).is_some());
    assert_eq!(row_count(&directory, "file_analysis"), 1);
}

/// A non UTF-8 path stores and reads no Serato row, and cannot overwrite a lossy-colliding file's row.
#[test]
fn a_non_lossless_serato_overview_is_not_persisted() {
    let directory = TempDir::new().expect("temporary directory");
    let cache = temporary_cache(&directory);
    let (non_lossless, lossless) = colliding_audio_files(&directory);
    cache
        .store_serato_overview(&lossless, &SeratoOverviewState::Absent)
        .expect("lossless row");

    cache
        .store_serato_overview(&non_lossless, &SeratoOverviewState::Unsupported)
        .expect("non lossless write");
    assert!(cache.get_serato_overview(&non_lossless).is_none());
    assert!(matches!(
        cache.get_serato_overview(&lossless),
        Some(SeratoOverviewState::Absent)
    ));
    assert_eq!(row_count(&directory, "serato_tag_cache"), 1);
}

/// A file whose real name contains U+FFFD keeps full persistent cache support.
#[test]
fn a_file_with_a_literal_replacement_character_still_caches() {
    let directory = TempDir::new().expect("temporary directory");
    let cache = temporary_cache(&directory);
    let (_, lossless) = colliding_audio_files(&directory);
    assert_eq!(lossless.file_name(), Some(Path::new(REPLACEMENT_NAME).as_os_str()));
    let record = analyze(&lossless);
    cache.store_analysis(&record).expect("measurements");

    assert!(cache.store_custom_gain(&lossless, Some(-1.5)).expect("gain edit"));
    assert!(cache.get_analysis(&lossless).is_some());
    assert_eq!(
        cache.get_custom_gain(&lossless, record.file_size, record.modified_time_ms),
        Some(-1.5)
    );
    assert!(cache.remove_analysis(&lossless).expect("remove"));
    assert!(cache.get_analysis(&lossless).is_none());
}
