pub fn user_name(uid: u32) -> Option<String> {
    crate::users::name_of(uid)
}

pub fn user_id(name: &str) -> Option<(u32, u32)> {
    if let Ok(uid) = name.parse::<u32>() {
        return Some((uid, primary_group(uid).unwrap_or(uid)));
    }
    crate::users::by_name(name).map(|entry| (entry.uid, entry.gid))
}

fn primary_group(uid: u32) -> Option<u32> {
    crate::users::by_uid(uid).map(|entry| entry.gid)
}

pub fn in_group(uid: u32, group: u32) -> bool {
    crate::users::by_uid(uid)
        .is_some_and(|entry| entry.gid == group || crate::users::groups_of(&entry).contains(&group))
}
