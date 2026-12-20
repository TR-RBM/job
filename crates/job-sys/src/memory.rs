pub fn wipe(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        // SAFETY: byte is a unique reference into the slice, so it is valid and aligned for a write.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
}

pub fn random(bytes: &mut [u8]) -> std::io::Result<()> {
    let mut filled = 0;
    while let Some(rest) = bytes.get_mut(filled..).filter(|rest| !rest.is_empty()) {
        // SAFETY: rest is a writable buffer of rest.len() bytes that lives until the call returns.
        let got = unsafe { libc::getrandom(rest.as_mut_ptr().cast(), rest.len(), 0) };
        match usize::try_from(got) {
            Ok(count) => filled = filled.saturating_add(count),
            Err(_) => {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_byte_is_zero_after_a_wipe() {
        let mut secret = *b"hunter2";
        wipe(&mut secret);
        assert_eq!(secret, [0; 7]);
        wipe(&mut []);
    }

    #[test]
    fn random_bytes_fill_the_whole_buffer() {
        let mut first = [0u8; 64];
        let mut second = [0u8; 64];
        random(&mut first).unwrap();
        random(&mut second).unwrap();
        assert_ne!(first, second);
        random(&mut []).unwrap();
    }
}
