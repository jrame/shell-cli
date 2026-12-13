//! Validate jump destinations and forwarding specifications.
fn port(value: &str, allow_zero: bool) -> bool {
    !value.is_empty()
        && value.bytes().all(|b| b.is_ascii_digit())
        && value.parse::<u16>().is_ok_and(|p| allow_zero || p != 0)
}

// Split colons outside IPv6 brackets. OpenSSH receives the original string.
fn parts(value: &str) -> Option<Vec<&str>> {
    if value.is_empty()
        || value.starts_with('-')
        || value.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let mut depth = false;
    let mut start = 0;
    let mut fields = Vec::new();
    for (index, ch) in value.char_indices() {
        match ch {
            '[' if !depth => depth = true,
            '[' => return None,
            ']' if depth => depth = false,
            ']' => return None,
            ':' if !depth => {
                fields.push(&value[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    if depth {
        return None;
    }
    fields.push(&value[start..]);
    Some(fields)
}

fn address(value: &str, bind: bool) -> bool {
    if bind && (value.is_empty() || value == "*") {
        return true;
    }
    if let Some(ip) = value.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return ip.parse::<std::net::Ipv6Addr>().is_ok();
    }
    !value.is_empty()
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

pub(super) fn valid_jump(value: &str) -> bool {
    let Some(fields) = parts(value) else {
        return false;
    };
    if !(1..=2).contains(&fields.len()) || (fields.len() == 2 && !port(fields[1], false)) {
        return false;
    }
    let target = fields[0];
    let host = if let Some((user, host)) = target.split_once('@') {
        if user.is_empty()
            || !user
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            return false;
        }
        host
    } else {
        target
    };
    address(host, false)
}

pub(super) fn valid_forward(value: &str, dynamic: bool, remote: bool) -> bool {
    let Some(fields) = parts(value) else {
        return false;
    };
    if dynamic {
        return match fields.as_slice() {
            [p] => port(p, false),
            [bind, p] => address(bind, true) && port(p, false),
            _ => false,
        };
    }
    match fields.as_slice() {
        [p, host, target] => port(p, remote) && address(host, false) && port(target, false),
        [bind, p, host, target] => {
            address(bind, true) && port(p, remote) && address(host, false) && port(target, false)
        }
        _ => false,
    }
}
