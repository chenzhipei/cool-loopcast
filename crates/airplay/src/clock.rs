//! 主时钟：整个进程只有这一个时间基准。
//!
//! 对时应答里的时间戳、同步包里的时间、发送泵的节拍都从这里读。
//! 音箱通过对时把自己的时钟对到这个时钟上。
//!
//! 做法：进程里第一次用到时读一次系统时间作为起点，之后只用单调时钟往前推。
//! 不能每次都读系统时间：Windows 校时会让系统时间跳变，音箱那边的"现在"也会
//! 跟着跳，声音就乱了。

use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use loopcast_proto::ntp;

struct Anchor {
    ntp: u64,
    instant: Instant,
}

fn anchor() -> &'static Anchor {
    static ANCHOR: OnceLock<Anchor> = OnceLock::new();
    ANCHOR.get_or_init(|| {
        let since_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Anchor {
            ntp: ntp::from_unix(since_epoch.as_secs(), since_epoch.subsec_nanos()),
            instant: Instant::now(),
        }
    })
}

/// 当前时间，NTP 时间戳。单调递增。
pub fn ntp_now() -> u64 {
    ntp_at(Instant::now())
}

/// 某个时刻对应的 NTP 时间戳。早于时钟起点的时刻按起点算。
pub fn ntp_at(instant: Instant) -> u64 {
    let anchor = anchor();
    ntp::add(
        anchor.ntp,
        instant.saturating_duration_since(anchor.instant),
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn is_monotonic_and_tracks_instants() {
        let first = ntp_now();
        let second = ntp_now();
        assert!(second >= first);

        let base = Instant::now();
        let later = base + Duration::from_millis(250);
        // 250 毫秒是 NTP 小数部分的四分之一，即 0x4000_0000。
        assert_eq!(ntp_at(later) - ntp_at(base), 0x4000_0000);
    }

    #[test]
    fn starts_near_the_wall_clock() {
        let wall = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let expected = ntp::from_unix(wall.as_secs(), 0) >> 32;
        let actual = ntp_now() >> 32;
        assert!(actual.abs_diff(expected) <= 2);
    }
}
