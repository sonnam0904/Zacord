// SPDX-License-Identifier: GPL-3.0-or-later
//
// zca-bridge — ánh xạ ổn định giữa **id Zalo** (chuỗi số, vd "2066197262842869307") và một
// **id nội bộ 64-bit**.
//
// Vì sao cần: id Zalo là chuỗi số có thể rất lớn; nhiều chỗ trong UI tiện dùng một id số 64-bit
// gọn (khoá map, element id...). Thay vì ép kiểu (rủi ro tràn), ta cấp phát một id nội bộ tuần
// tự cho mỗi id Zalo gặp lần đầu và nhớ ánh xạ hai chiều (user/group tách không gian id).

use std::collections::HashMap;

/// Loại thread, để id user và group không đụng nhau trong không gian id nội bộ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerKind {
    User,
    Group,
}

#[derive(Default)]
pub struct PeerMap {
    user_to_local: HashMap<String, u64>,
    group_to_local: HashMap<String, u64>,
    local_to_zalo: HashMap<u64, (String, PeerKind)>,
    next: u64, // id kế tiếp - 1 (0 = invalid)
}

impl PeerMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Trả về id nội bộ ổn định cho (zaloId, kind). Lần đầu gặp → cấp phát mới; các lần sau →
    /// trả đúng id đã cấp. 0 dành cho "không hợp lệ" (zaloId rỗng).
    pub fn to_local(&mut self, zalo_id: &str, kind: PeerKind) -> u64 {
        if zalo_id.is_empty() {
            return 0;
        }
        let table = match kind {
            PeerKind::User => &mut self.user_to_local,
            PeerKind::Group => &mut self.group_to_local,
        };
        if let Some(id) = table.get(zalo_id) {
            return *id;
        }
        self.next += 1;
        let local = self.next;
        table.insert(zalo_id.to_string(), local);
        self.local_to_zalo.insert(local, (zalo_id.to_string(), kind));
        local
    }

    /// Tra ngược id nội bộ → (zaloId, kind). None nếu chưa từng ánh xạ.
    pub fn to_zalo(&self, local_id: u64) -> Option<(&str, PeerKind)> {
        self.local_to_zalo.get(&local_id).map(|(id, kind)| (id.as_str(), *kind))
    }

    /// Số ánh xạ hiện có (phục vụ test/giám sát).
    pub fn len(&self) -> usize {
        self.local_to_zalo.len()
    }

    pub fn is_empty(&self) -> bool {
        self.local_to_zalo.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_and_separate_spaces() {
        let mut m = PeerMap::new();
        let u = m.to_local("123", PeerKind::User);
        let g = m.to_local("123", PeerKind::Group);
        assert_ne!(u, g);
        assert_eq!(m.to_local("123", PeerKind::User), u);
        assert_eq!(m.to_local("", PeerKind::User), 0);
        assert_eq!(m.to_zalo(g), Some(("123", PeerKind::Group)));
        assert_eq!(m.to_zalo(99), None);
        assert_eq!(m.len(), 2);
    }
}
