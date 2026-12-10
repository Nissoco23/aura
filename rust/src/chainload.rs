// SPDX-License-Identifier: MIT AND GPL-2.0-only
#![deny(unsafe_op_in_unsafe_fn)]

use crate::c_size_t;
use crate::gpt;
use crate::nvme;
use crate::println;
use crate::trial;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_void, CStr};
use fatfs::{FileSystem, FsOptions, Read};
use uuid::Uuid;

extern "C" {
    static chip_id: u32;
}

/*
 * T8152 never takes a trial: spending an aura-try marker is a write to the boot NVMe, and on
 * J804 that write leaves NVMe unusable. chainload.c offers no trial buffer there; this keeps
 * any other caller from doing so.
 */
const T8152: u32 = 0x8152;

#[derive(Debug)]
pub enum Error {
    FATError(fatfs::Error<nvme::Error>),
    GPTError(gpt::Error<nvme::Error>),
    BadArgs,
    PartitionNotFound,
    FileNotFound,
    AmbiguousFile,
    InvalidFile,
    OutOfMemory,
    UnexpectedEof,
}

impl From<fatfs::Error<nvme::Error>> for Error {
    fn from(err: fatfs::Error<nvme::Error>) -> Error {
        Error::FATError(err)
    }
}

fn valid_fat_path(path: &str) -> bool {
    !path.is_empty()
        && path
            .bytes()
            .all(|byte| (0x20..0x7f).contains(&byte) && byte != b';' && byte != b'\\')
        && path
            .split('/')
            .all(|component| !component.is_empty() && component != "." && component != "..")
}

#[cfg(test)]
mod path_tests {
    use super::valid_fat_path;

    #[test]
    fn stage1_path_grammar() {
        assert!(valid_fat_path("aurora/stage2.bin"));
        for path in [
            "aurora/a\0b",
            "aurora/a\x1fb",
            "aurora//b",
            "aurora/./b",
            "aurora/../b",
        ] {
            assert!(!valid_fat_path(path), "accepted {path:?}");
        }
    }
}

impl From<gpt::Error<nvme::Error>> for Error {
    fn from(err: gpt::Error<nvme::Error>) -> Error {
        Error::GPTError(err)
    }
}

type Root<'a> =
    fatfs::Dir<'a, nvme::NVMEStorage, fatfs::NullTimeProvider, fatfs::LossyOemCpConverter>;

fn read_file(root: &Root, path: &str) -> Result<Vec<u8>, Error> {
    let (parent, file_name) = path.rsplit_once('/').unwrap_or(("", path));
    let dir = if parent.is_empty() {
        root.clone()
    } else {
        root.open_dir(parent)?
    };
    let mut matched = None;
    for result in dir.iter() {
        let entry = result?;
        if entry.eq_name(file_name) {
            if matched.is_some() {
                return Err(Error::AmbiguousFile);
            }
            matched = Some(entry);
        }
    }
    let entry = matched.ok_or(Error::FileNotFound)?;
    if !entry.is_file() {
        return Err(Error::InvalidFile);
    }
    let size = entry.len() as usize;
    if size == 0 || size > 256 * 1024 * 1024 {
        return Err(Error::InvalidFile);
    }
    let mut file = entry.to_file();

    println!("File size: {}", size);

    let mut buf = Vec::new();
    buf.try_reserve_exact(size)
        .map_err(|_| Error::OutOfMemory)?;
    buf.resize(size, 0);
    let mut slice = &mut buf[..];
    while !slice.is_empty() {
        let read = file.read(slice)?;
        if read == 0 {
            return Err(Error::UnexpectedEof);
        }
        slice = &mut slice[read..];
    }
    println!("File read successfully");

    Ok(buf)
}

/// Spend an armed aura-try marker at the ESP root and return the path it names (trial.rs), if
/// `valid` accepts it.
fn take_trial(root: &Root, offset: u64, sectors: u64, valid: fn(&str) -> bool) -> Option<String> {
    let entry = root
        .iter()
        .filter_map(|r| r.ok())
        .find(|e| e.is_file() && e.eq_name(trial::MARKER))?;
    let len = entry.len() as usize;
    if len < trial::ARMED.len() + 2 || len > nvme::SECTOR_SIZE {
        println!("aura-try: ignoring a marker of {} bytes", len);
        return None;
    }
    let mut contents = vec![0u8; len];
    let mut file = entry.to_file();
    let mut slice = &mut contents[..];
    while !slice.is_empty() {
        match file.read(slice) {
            Ok(0) | Err(_) => return None,
            Ok(n) => slice = &mut slice[n..],
        }
    }
    let Some(path) = trial::armed_path(&contents) else {
        println!("aura-try: marker is spent");
        return None;
    };
    if !valid(path) {
        println!("aura-try: ignoring an invalid path");
        return None;
    }
    let first = file.extents().next()?.ok()?;
    let block = first.offset / nvme::SECTOR_SIZE as u64;
    if first.offset % nvme::SECTOR_SIZE as u64 != 0 || block >= sectors {
        println!("aura-try: marker data is not block aligned");
        return None;
    }
    if !trial::spend(&mut trial::Nvme(1), offset + block, &contents) {
        println!("aura-try: could not spend the marker, booting the configured image");
        return None;
    }
    println!("aura-try: marker spent, trying {}", path);
    Some(String::from(path))
}

/// Open the FAT file system of the partition `uuid`; also its first block and length.
fn open_esp(uuid: Uuid) -> Result<(FileSystem<nvme::NVMEStorage>, u64, u64), Error> {
    let part = {
        let storage = nvme::NVMEStorage::new(1, 0);
        let mut pt = gpt::GPT::new(storage)?;

        println!("Searching for the requested partition");
        pt.find_by_partuuid(uuid)?.ok_or(Error::PartitionNotFound)?
    };

    let offset = part.get_starting_lba();
    let sectors = part
        .get_ending_lba()
        .checked_sub(offset)
        .and_then(|n| n.checked_add(1))
        .ok_or(Error::BadArgs)?;

    println!("Partition offset: {}", offset);

    let storage = nvme::NVMEStorage::new(1, offset)
        .with_extent(sectors)
        .map_err(|_| Error::BadArgs)?
        .with_read_budget(512 * 1024 * 1024 / 4096);
    let opts = FsOptions::new().update_accessed_date(false);

    Ok((FileSystem::new(storage, opts)?, offset, sectors))
}

/// A boot= trial names "<kernel>;<dtb>;<initramfs>[;<initramfs>...]", the initramfs `-` for none
/// (a lone field only), with at most BOOT_INITRD_MAX (boot_spec.h) initramfs pieces.
fn valid_boot_trial(line: &str) -> bool {
    const BOOT_INITRD_MAX: usize = 8;
    let fields: Vec<&str> = line.split(';').collect();
    if fields.len() < 3 || fields.len() > 2 + BOOT_INITRD_MAX {
        return false;
    }
    if fields.len() == 3 && fields[2] == "-" {
        return valid_fat_path(fields[0]) && valid_fat_path(fields[1]);
    }
    if fields[2..].iter().any(|&f| f == "-") {
        return false;
    }
    fields.iter().all(|f| valid_fat_path(f))
}

/*
 * trial: None to leave any aura-try marker alone. Otherwise a NUL-terminated buffer: empty to
 * take an armed marker (and receive the path it names), or the path of a trial already taken.
 */
fn load_image(
    spec: &str,
    proxy_request: Option<&mut bool>,
    trial: Option<&mut [u8]>,
) -> Result<Vec<u8>, Error> {
    println!("Chainloading from the ESP");

    let mut args = spec.split(';');

    let uuid = Uuid::parse_str(args.next().ok_or(Error::BadArgs)?).or(Err(Error::BadArgs))?;
    let path = args.next().ok_or(Error::BadArgs)?;
    if args.next().is_some() || !valid_fat_path(path) {
        return Err(Error::BadArgs);
    }

    let (fs, offset, sectors) = open_esp(uuid)?;
    let root = fs.root_dir();
    // An "aura-proxy" file at the ESP root asks Stage 1 to wait for a host before booting.
    if let Some(marker) = proxy_request {
        *marker = false;
        for result in root.iter() {
            let entry = result?;
            if entry.is_file() && entry.eq_name("aura-proxy") {
                *marker = true;
            }
        }
    }

    if let Some(buf) = trial {
        let taken = match buf.iter().position(|&b| b == 0) {
            Some(0) => take_trial(&root, offset, sectors, valid_fat_path),
            Some(end) => core::str::from_utf8(&buf[..end]).ok().map(String::from),
            None => None,
        };
        buf[0] = 0;
        if let Some(try_path) = taken {
            if try_path.len() < buf.len() {
                match read_file(&root, &try_path) {
                    Ok(image) => {
                        buf[..try_path.len()].copy_from_slice(try_path.as_bytes());
                        buf[try_path.len()] = 0;
                        return Ok(image);
                    }
                    Err(err) => {
                        println!("aura-try: {:?}, booting the configured image", err);
                    }
                }
            }
        }
    }

    read_file(&root, path)
}

#[no_mangle]
pub unsafe extern "C" fn rust_load_image(
    raw_spec: *const c_char,
    image: *mut *mut c_void,
    size: *mut c_size_t,
    proxy_request: *mut bool,
    trial: *mut c_char,
    trial_capacity: c_size_t,
) -> c_int {
    if raw_spec.is_null() || image.is_null() || size.is_null() {
        return -1;
    }
    let Ok(spec) = (unsafe { CStr::from_ptr(raw_spec).to_str() }) else {
        return -1;
    };

    let marker = unsafe { proxy_request.as_mut() };
    let trial = if trial.is_null() || trial_capacity == 0 {
        None
    } else if unsafe { chip_id } == T8152 {
        println!("aura-try: never taken on T8152");
        None
    } else {
        Some(unsafe { core::slice::from_raw_parts_mut(trial as *mut u8, trial_capacity) })
    };
    match load_image(spec, marker, trial) {
        Ok(buf) => {
            let buf = Box::leak(buf.into_boxed_slice());
            unsafe {
                *size = buf.len();
                *image = buf.as_mut_ptr() as *mut c_void;
            }
            0
        }
        Err(err) => {
            println!("Chainload failed: {:?}", err);
            -1
        }
    }
}

/// Read the file spec names (PARTUUID;path) into dst, at most cap bytes, with nothing allocated:
/// for files larger than aura's heap. In .rodata, which aura maps executable, as .text is full.
#[cfg(feature = "sptm_virt_esp")]
#[no_mangle]
#[link_section = ".rodata.xtext"]
pub unsafe extern "C" fn rust_read_into(
    raw_spec: *const c_char,
    dst: *mut c_void,
    cap: c_size_t,
    size: *mut c_size_t,
) -> c_int {
    if raw_spec.is_null() || dst.is_null() || size.is_null() {
        return -1;
    }
    let Ok(spec) = (unsafe { CStr::from_ptr(raw_spec).to_str() }) else {
        return -1;
    };
    let dst = unsafe { core::slice::from_raw_parts_mut(dst as *mut u8, cap) };
    match read_into(spec, dst) {
        Ok(n) => {
            unsafe { *size = n };
            0
        }
        Err(err) => {
            println!("Read failed: {:?}", err);
            -1
        }
    }
}

#[cfg(feature = "sptm_virt_esp")]
#[link_section = ".rodata.xtext"]
fn read_into(spec: &str, dst: &mut [u8]) -> Result<usize, Error> {
    let (uuid, path) = spec.split_once(';').ok_or(Error::BadArgs)?;
    let uuid = Uuid::parse_str(uuid).or(Err(Error::BadArgs))?;
    if !valid_fat_path(path) {
        return Err(Error::BadArgs);
    }
    let part = {
        let mut pt = gpt::GPT::new(nvme::NVMEStorage::new(1, 0))?;
        pt.find_by_partuuid(uuid)?.ok_or(Error::PartitionNotFound)?
    };
    let offset = part.get_starting_lba();
    let sectors = part
        .get_ending_lba()
        .checked_sub(offset)
        .and_then(|n| n.checked_add(1))
        .ok_or(Error::BadArgs)?;
    let storage = nvme::NVMEStorage::new(1, offset)
        .with_extent(sectors)
        .map_err(|_| Error::BadArgs)?
        .with_read_budget(512 * 1024 * 1024 / 4096);
    let fs = FileSystem::new(storage, FsOptions::new().update_accessed_date(false))?;
    let root = fs.root_dir();
    let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
    let dir = if parent.is_empty() {
        root.clone()
    } else {
        root.open_dir(parent)?
    };
    let mut found = None;
    for result in dir.iter() {
        let entry = result?;
        if entry.is_file() && entry.eq_name(name) {
            found = Some(entry);
            break;
        }
    }
    let entry = found.ok_or(Error::FileNotFound)?;
    let size = entry.len() as usize;
    if size > dst.len() {
        return Err(Error::OutOfMemory);
    }
    let mut file = entry.to_file();
    let mut slice = &mut dst[..size];
    while !slice.is_empty() {
        let read = file.read(slice)?;
        if read == 0 {
            return Err(Error::UnexpectedEof);
        }
        slice = &mut slice[read..];
    }
    Ok(size)
}

/// boot= trials (boot_storage.c): spend an armed aura-try marker on the ESP `raw_uuid` and copy
/// the "<kernel>;<dtb>;<initramfs>[;...]" line it names, NUL-terminated, into `buf`. 0 once one is taken.
#[no_mangle]
pub unsafe extern "C" fn rust_take_boot_trial(
    raw_uuid: *const c_char,
    buf: *mut c_char,
    capacity: c_size_t,
) -> c_int {
    if raw_uuid.is_null() || buf.is_null() || capacity == 0 {
        return -1;
    }
    let Some(uuid) = (unsafe { CStr::from_ptr(raw_uuid).to_str() })
        .ok()
        .and_then(|s| Uuid::parse_str(s).ok())
    else {
        return -1;
    };
    let (fs, offset, sectors) = match open_esp(uuid) {
        Ok(esp) => esp,
        Err(err) => {
            println!("aura-try: {:?}", err);
            return -1;
        }
    };
    let Some(line) = take_trial(&fs.root_dir(), offset, sectors, valid_boot_trial) else {
        return -1;
    };
    if line.len() >= capacity {
        return -1;
    }
    let out = unsafe { core::slice::from_raw_parts_mut(buf as *mut u8, capacity) };
    out[..line.len()].copy_from_slice(line.as_bytes());
    out[line.len()] = 0;
    0
}

/// First line of a log file rust_esp_overwrite_log() may overwrite: the file must already hold it,
/// so blocks are written only into a file that reads back as one of these logs.
const ESP_LOG_MAGIC: &[u8] = b"AURA-WINMU-LOG v1\n";

/// winmu ESP Stage 2: overwrite the existing file `name` at the root of the ESP `raw_uuid` with
/// the `len` bytes at `data` (which start with ESP_LOG_MAGIC), padded with newlines to the file's
/// length. Only the file's own data blocks are written, in place: no FAT, directory entry or
/// size changes, nothing created. The file must be a whole number of blocks, at most 4 MiB, and
/// must already start with ESP_LOG_MAGIC; every block is read before it is written, and the
/// first is read back after the flush. 0 on success.
#[no_mangle]
pub unsafe extern "C" fn rust_esp_overwrite_log(
    raw_uuid: *const c_char,
    raw_name: *const c_char,
    data: *const u8,
    len: c_size_t,
) -> c_int {
    use trial::Blocks;
    const BS: usize = nvme::SECTOR_SIZE;
    if raw_uuid.is_null() || raw_name.is_null() || data.is_null() {
        return -1;
    }
    let src = unsafe { core::slice::from_raw_parts(data, len) };
    if !src.starts_with(ESP_LOG_MAGIC) {
        return -1;
    }
    let Some(uuid) = (unsafe { CStr::from_ptr(raw_uuid).to_str() })
        .ok()
        .and_then(|s| Uuid::parse_str(s).ok())
    else {
        return -1;
    };
    let Ok(name) = (unsafe { CStr::from_ptr(raw_name).to_str() }) else {
        return -1;
    };
    let (fs, offset, sectors) = match open_esp(uuid) {
        Ok(esp) => esp,
        Err(err) => {
            println!("esp-log: {:?}", err);
            return -1;
        }
    };
    let root = fs.root_dir();
    let Some(entry) = root.iter().filter_map(|r| r.ok()).find(|e| e.is_file() && e.eq_name(name))
    else {
        println!("esp-log: no {} on the ESP; nothing written", name);
        return -1;
    };
    let size = entry.len() as usize;
    if size == 0 || size % BS != 0 || size > 4 * 1024 * 1024 {
        println!("esp-log: {} is {} bytes, not 1 to 1024 whole blocks; nothing written", name, size);
        return -1;
    }
    let mut file = entry.to_file();
    let mut blocks: Vec<u64> = Vec::new();
    for ext in file.extents() {
        let Ok(ext) = ext else {
            return -1;
        };
        if ext.offset % BS as u64 != 0 || ext.size as usize % BS != 0 {
            println!("esp-log: {} is not block aligned; nothing written", name);
            return -1;
        }
        let first = ext.offset / BS as u64;
        let n = ext.size as u64 / BS as u64;
        match first.checked_add(n) {
            Some(end) if end <= sectors => {}
            _ => return -1,
        }
        for i in 0..n {
            blocks.push(offset + first + i);
        }
    }
    if blocks.len() != size / BS {
        return -1;
    }
    let mut dev = trial::Nvme(1);
    let mut block = nvme::alloc_sector_buf();
    let mut check = nvme::alloc_sector_buf();
    if !dev.read(blocks[0], &mut check) || !check.0.starts_with(ESP_LOG_MAGIC) {
        println!("esp-log: {} does not start with the log header; nothing written", name);
        return -1;
    }
    // The newest bytes if the log is longer than the file: keep its header line, then the tail.
    let body = &src[ESP_LOG_MAGIC.len()..];
    let room = size - ESP_LOG_MAGIC.len();
    let body = if body.len() > room { &body[body.len() - room..] } else { body };
    let byte_at = |i: usize| -> u8 {
        if i < ESP_LOG_MAGIC.len() {
            ESP_LOG_MAGIC[i]
        } else {
            body.get(i - ESP_LOG_MAGIC.len()).copied().unwrap_or(b'\n')
        }
    };
    let mut first_written = [0u8; BS];
    for (n, &lba) in blocks.iter().enumerate() {
        if !dev.read(lba, &mut check) {
            println!("esp-log: read of block {} failed; stopping", n);
            return -1;
        }
        for (j, b) in block.0.iter_mut().enumerate() {
            *b = byte_at(n * BS + j);
        }
        if n == 0 {
            first_written.copy_from_slice(&block.0);
        }
        if !dev.write(lba, &block) {
            println!("esp-log: write of block {} failed; stopping", n);
            return -1;
        }
    }
    if !dev.flush() || !dev.read(blocks[0], &mut check) || check.0 != first_written {
        println!("esp-log: {} did not read back", name);
        return -1;
    }
    println!("esp-log: {} bytes written to {} ({} blocks)", src.len().min(size), name, blocks.len());
    0
}

#[no_mangle]
pub unsafe extern "C" fn rust_free_image(image: *mut c_void, size: c_size_t) {
    if !image.is_null() {
        let slice = core::ptr::slice_from_raw_parts_mut(image as *mut u8, size);
        drop(unsafe { Box::from_raw(slice) });
    }
}
