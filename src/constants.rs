#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KakaoTalkClient {
    Legacy,
    Qt6,
}

impl KakaoTalkClient {
    pub fn from_exe_name_wide(name: &[u16]) -> Option<Self> {
        if wide_eq_ignore_ascii_case(name, "KakaoTalkUI.exe") {
            Some(Self::Qt6)
        } else if wide_eq_ignore_ascii_case(name, "KakaoTalk.exe") {
            Some(Self::Legacy)
        } else {
            None
        }
    }
}

fn wide_eq_ignore_ascii_case(wide: &[u16], ascii: &str) -> bool {
    let bytes = ascii.as_bytes();
    if wide.len() != bytes.len() {
        return false;
    }
    wide.iter().zip(bytes.iter()).all(|(&w, &b)| {
        w <= 0x7f && (w as u8).eq_ignore_ascii_case(&b)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn from_exe_name_wide_matches_case_insensitively() {
        assert_eq!(
            KakaoTalkClient::from_exe_name_wide(&to_wide("KakaoTalkUI.exe")),
            Some(KakaoTalkClient::Qt6)
        );
        assert_eq!(
            KakaoTalkClient::from_exe_name_wide(&to_wide("kakaotalkui.EXE")),
            Some(KakaoTalkClient::Qt6)
        );
        assert_eq!(
            KakaoTalkClient::from_exe_name_wide(&to_wide("KakaoTalk.exe")),
            Some(KakaoTalkClient::Legacy)
        );
        assert_eq!(
            KakaoTalkClient::from_exe_name_wide(&to_wide("KAKAOTALK.exe")),
            Some(KakaoTalkClient::Legacy)
        );
        assert_eq!(
            KakaoTalkClient::from_exe_name_wide(&to_wide("notepad.exe")),
            None
        );
        assert_eq!(
            KakaoTalkClient::from_exe_name_wide(&to_wide("KakaoTalkUI.exe ")),
            None
        );
    }
}
