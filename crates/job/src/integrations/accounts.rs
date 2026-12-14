use std::ffi::{CStr, CString};

fn with_passwd<T>(
    lookup: impl Fn(&mut libc::passwd, &mut [u8], &mut *mut libc::passwd) -> libc::c_int,
    take: impl Fn(&libc::passwd) -> T,
) -> Option<T> {
    let mut buffer = vec![0u8; 4096];
    loop {
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        let result = lookup(&mut entry, &mut buffer, &mut found);
        if result == libc::ERANGE && buffer.len() < (1 << 20) {
            buffer.resize(buffer.len() * 4, 0);
            continue;
        }
        return (result == 0 && !found.is_null()).then(|| take(&entry));
    }
}

pub fn user_name(uid: u32) -> Option<String> {
    with_passwd(
        |entry, buffer, found| unsafe {
            libc::getpwuid_r(uid, entry, buffer.as_mut_ptr().cast(), buffer.len(), found)
        },
        |entry| {
            unsafe { CStr::from_ptr(entry.pw_name) }
                .to_string_lossy()
                .into_owned()
        },
    )
}

pub fn user_id(name: &str) -> Option<(u32, u32)> {
    if let Ok(uid) = name.parse::<u32>() {
        return Some((uid, primary_group(uid).unwrap_or(uid)));
    }
    let name = CString::new(name).ok()?;
    with_passwd(
        |entry, buffer, found| unsafe {
            libc::getpwnam_r(
                name.as_ptr(),
                entry,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                found,
            )
        },
        |entry| (entry.pw_uid, entry.pw_gid),
    )
}

fn primary_group(uid: u32) -> Option<u32> {
    with_passwd(
        |entry, buffer, found| unsafe {
            libc::getpwuid_r(uid, entry, buffer.as_mut_ptr().cast(), buffer.len(), found)
        },
        |entry| entry.pw_gid,
    )
}

pub fn in_group(uid: u32, group: u32) -> bool {
    let Some(name) = user_name(uid).and_then(|name| CString::new(name).ok()) else {
        return false;
    };
    let primary = primary_group(uid).unwrap_or(u32::MAX);
    if primary == group {
        return true;
    }
    let mut groups = vec![0 as libc::gid_t; 64];
    loop {
        let mut count = groups.len() as libc::c_int;
        let result =
            unsafe { libc::getgrouplist(name.as_ptr(), primary, groups.as_mut_ptr(), &mut count) };
        if result >= 0 {
            groups.truncate(count as usize);
            return groups.contains(&group);
        }
        if count as usize <= groups.len() || groups.len() >= 65536 {
            return false;
        }
        groups.resize(count as usize, 0);
    }
}
