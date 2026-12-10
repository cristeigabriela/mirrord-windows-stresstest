//! fsops [--root DIR] [--big-mb N]: a local file system round trip under DIR/fsops-<pid>.
//!
//! Presses on: the file hooks on local paths: create, write, read, append, truncate, rename,
//! copy, enumerate, metadata, delete-on-close, many threads at once, and recursive delete.
//! In trace-only mode every call goes through the hooks and must reach the local disk intact.
//! Pass: every read returns what was written, every listing is the exact expected set, and
//! the work folder is gone at the end.

use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::windows::io::{FromRawHandle, RawHandle},
    path::{Path, PathBuf},
    ptr, thread,
    time::Instant,
};

use mwst_probes::{checksum, fail, metric, ok, pattern, setup_error, start, wide};
use windows_sys::Win32::{
    Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE},
    Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_DELETE_ON_CLOSE,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    },
};

const SIZES: [usize; 4] = [0, 1, 4096, 65537];
const WRITER_THREADS: u64 = 16;
const WRITES_PER_THREAD: u64 = 50;

/// Counts what the probe wrote, for the `ok` line.
#[derive(Default)]
struct Tally {
    files: u64,
    bytes: u64,
}

impl Tally {
    fn write(&mut self, path: &Path, content: &[u8]) {
        fs::write(path, content)
            .unwrap_or_else(|error| fail(format!("write {}: {error}", path.display())));
        self.files += 1;
        self.bytes += content.len() as u64;
    }
}

fn read(path: &Path) -> Vec<u8> {
    fs::read(path).unwrap_or_else(|error| fail(format!("read {}: {error}", path.display())))
}

fn expect_content(path: &Path, expected: &[u8], step: &str) {
    let actual = read(path);
    if actual.len() != expected.len() || checksum(&actual) != checksum(expected) {
        fail(format!(
            "{step}: {} holds {} bytes (checksum {:016x}), expected {} bytes (checksum {:016x})",
            path.display(),
            actual.len(),
            checksum(&actual),
            expected.len(),
            checksum(expected)
        ));
    }
}

fn expect_names(dir: &Path, expected: &[&str]) {
    let actual: BTreeSet<String> = fs::read_dir(dir)
        .unwrap_or_else(|error| fail(format!("read_dir {}: {error}", dir.display())))
        .map(|entry| {
            entry
                .unwrap_or_else(|error| fail(format!("read_dir {} entry: {error}", dir.display())))
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let expected: BTreeSet<String> = expected.iter().map(|name| (*name).to_owned()).collect();
    if actual != expected {
        fail(format!(
            "{} lists {actual:?}, expected {expected:?}",
            dir.display()
        ));
    }
}

/// A file opened with FILE_FLAG_DELETE_ON_CLOSE must exist while open and vanish on close.
fn delete_on_close(path: &Path, tally: &mut Tally) {
    let wide_path = wide(path);
    let share_all = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    let handle = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            GENERIC_WRITE,
            share_all,
            ptr::null(),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_DELETE_ON_CLOSE,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        fail(format!(
            "CreateFileW delete-on-close {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: CreateFileW succeeded, so the handle is open and ours.
    let mut file = unsafe { File::from_raw_handle(handle as RawHandle) };
    let content = pattern(7, 1000);
    file.write_all(&content)
        .unwrap_or_else(|error| fail(format!("write delete-on-close file: {error}")));
    tally.files += 1;
    tally.bytes += content.len() as u64;
    if !path.exists() {
        fail(format!(
            "{} is missing while its delete-on-close handle is open",
            path.display()
        ));
    }
    drop(file);
    if path.exists() {
        fail(format!(
            "{} still exists after its delete-on-close handle closed",
            path.display()
        ));
    }
}

/// Each thread writes and reads back its own file, over and over, all threads at once.
fn parallel_writers(dir: &Path) -> Tally {
    fs::create_dir(dir)
        .unwrap_or_else(|error| fail(format!("create_dir {}: {error}", dir.display())));
    let results: Vec<Result<u64, String>> = thread::scope(|scope| {
        let handles: Vec<_> = (0..WRITER_THREADS)
            .map(|worker| {
                scope.spawn(move || {
                    let path = dir.join(format!("t{worker:02}.bin"));
                    let mut bytes = 0u64;
                    for turn in 0..WRITES_PER_THREAD {
                        let content = pattern(worker * 1000 + turn, 1024 + (turn as usize) * 13);
                        fs::write(&path, &content)
                            .map_err(|error| format!("write {}: {error}", path.display()))?;
                        let mut actual = Vec::new();
                        File::open(&path)
                            .and_then(|mut file| file.read_to_end(&mut actual))
                            .map_err(|error| format!("read {}: {error}", path.display()))?;
                        if actual != content {
                            return Err(format!(
                                "{} turn {turn}: read {} bytes back, wrote {}, or the bytes differ",
                                path.display(),
                                actual.len(),
                                content.len()
                            ));
                        }
                        bytes += content.len() as u64;
                    }
                    Ok(bytes)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Err("writer thread panicked".to_owned()))
            })
            .collect()
    });
    let mut tally = Tally::default();
    for result in results {
        tally.bytes += result.unwrap_or_else(|error| fail(error));
        tally.files += 1;
    }
    tally
}

fn main() {
    let mut args = start("fsops");
    let root: PathBuf = args.value("--root", PathBuf::from("."));
    let big_mb: usize = args.value("--big-mb", 4);
    args.finish();

    let started = Instant::now();
    let base = root.join(format!("fsops-{}", std::process::id()));
    if base.exists() {
        fs::remove_dir_all(&base)
            .unwrap_or_else(|error| setup_error(format!("clear {}: {error}", base.display())));
    }
    let data = base.join("a").join("b").join("data");
    fs::create_dir_all(&data)
        .unwrap_or_else(|error| fail(format!("create_dir_all {}: {error}", data.display())));
    let mut tally = Tally::default();

    // Small and odd sizes: empty, one byte, one page, and one byte past 64 KiB.
    for (seed, size) in SIZES.iter().enumerate() {
        let path = data.join(format!("f{size}.bin"));
        let content = pattern(seed as u64, *size);
        tally.write(&path, &content);
        expect_content(&path, &content, "read back");
        let length = fs::metadata(&path)
            .unwrap_or_else(|error| fail(format!("metadata {}: {error}", path.display())))
            .len();
        if length != *size as u64 {
            fail(format!(
                "metadata of {} says {length} bytes, expected {size}",
                path.display()
            ));
        }
    }

    let big_path = data.join("big.bin");
    let big = pattern(99, big_mb << 20);
    let write_started = Instant::now();
    tally.write(&big_path, &big);
    let write_us = write_started.elapsed().as_micros().max(1) as u64;
    expect_content(&big_path, &big, "big read back");

    // Append to the 1-byte file.
    let append_path = data.join("f1.bin");
    let tail = b"appended tail";
    OpenOptions::new()
        .append(true)
        .open(&append_path)
        .and_then(|mut file| file.write_all(tail))
        .unwrap_or_else(|error| fail(format!("append {}: {error}", append_path.display())));
    tally.bytes += tail.len() as u64;
    let mut appended = pattern(1, 1);
    appended.extend_from_slice(tail);
    expect_content(&append_path, &appended, "append");

    // Truncate the page-sized file, then extend it: the new bytes must read as zeros.
    let truncate_path = data.join("f4096.bin");
    let page = pattern(2, 4096);
    let set_len = |length: u64| {
        OpenOptions::new()
            .write(true)
            .open(&truncate_path)
            .and_then(|file| file.set_len(length))
            .unwrap_or_else(|error| {
                fail(format!(
                    "set_len({length}) {}: {error}",
                    truncate_path.display()
                ))
            });
    };
    set_len(100);
    expect_content(&truncate_path, &page[..100], "truncate");
    set_len(200);
    let mut extended = page[..100].to_vec();
    extended.resize(200, 0);
    expect_content(&truncate_path, &extended, "extend");

    // Rename, then copy.
    let odd = pattern(3, 65537);
    let renamed = data.join("renamed.bin");
    fs::rename(data.join("f65537.bin"), &renamed)
        .unwrap_or_else(|error| fail(format!("rename: {error}")));
    if data.join("f65537.bin").exists() {
        fail("f65537.bin still exists after the rename");
    }
    expect_content(&renamed, &odd, "rename");
    let copied = data.join("copy.bin");
    let copied_bytes =
        fs::copy(&renamed, &copied).unwrap_or_else(|error| fail(format!("copy: {error}")));
    if copied_bytes != odd.len() as u64 {
        fail(format!(
            "copy reported {copied_bytes} bytes, expected {}",
            odd.len()
        ));
    }
    tally.files += 1;
    tally.bytes += copied_bytes;
    expect_content(&copied, &odd, "copy");

    expect_names(
        &data,
        &[
            "f0.bin",
            "f1.bin",
            "f4096.bin",
            "renamed.bin",
            "copy.bin",
            "big.bin",
        ],
    );
    expect_names(&base, &["a"]);

    delete_on_close(&base.join("delete-on-close.tmp"), &mut tally);

    let writers = parallel_writers(&base.join("threads"));
    tally.files += writers.files;
    tally.bytes += writers.bytes;

    fs::remove_dir_all(&base)
        .unwrap_or_else(|error| fail(format!("remove_dir_all {}: {error}", base.display())));
    if base.exists() {
        fail(format!(
            "{} still exists after remove_dir_all",
            base.display()
        ));
    }

    let big_bytes = big.len() as u64;
    metric("write_mb_s", big_bytes * 1_000_000 / write_us / (1 << 20));
    metric("elapsed_ms", started.elapsed().as_millis() as u64);
    ok(format!("files={} bytes={}", tally.files, tally.bytes));
}
