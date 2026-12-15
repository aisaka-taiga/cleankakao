#[derive(Clone, Copy, PartialEq, Eq)]
pub enum KakaoTalkClient {
    Legacy,
    Qt6,
}

impl KakaoTalkClient {
    pub fn from_exe_name(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("KakaoTalkUI.exe") {
            Some(Self::Qt6)
        } else if name.eq_ignore_ascii_case("KakaoTalk.exe") {
            Some(Self::Legacy)
        } else {
            None
        }
    }
}
