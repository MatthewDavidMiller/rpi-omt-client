//! Operator-selectable audio buffering profile: trades lip-sync latency for
//! resilience against Wi-Fi bursts and stalls.

use omt_common::Error;

/// How the receiver sizes its audio jitter cushion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioProfile {
    /// Starts at low latency (100 ms prefill, 160 ms target) and automatically
    /// widens up to 400 ms when Wi-Fi stalls or jitter spikes occur, then
    /// gently recovers when the link calms down.
    #[default]
    Auto,
    /// Fixed low-latency buffering (100 ms prefill, 160 ms target) for wired
    /// or clean Wi-Fi links where tight lip-sync is preferred.
    LowLatency,
    /// Deeper cushion (160 ms prefill, 320 ms base target, adaptive up to
    /// 500 ms) for congested or weak Wi-Fi links.
    HighResilience,
}

impl AudioProfile {
    pub const ALL: [Self; 3] = [Self::Auto, Self::LowLatency, Self::HighResilience];

    pub fn parse(raw: &str) -> Result<Self, Error> {
        match raw.trim() {
            "auto" => Ok(Self::Auto),
            "low-latency" => Ok(Self::LowLatency),
            "high-resilience" => Ok(Self::HighResilience),
            other => Err(Error::new(format!(
                "Invalid audio resilience profile: {other}. Expected auto, low-latency, or \
                 high-resilience."
            ))),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::LowLatency => "low-latency",
            Self::HighResilience => "high-resilience",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (adaptive)",
            Self::LowLatency => "Low latency",
            Self::HighResilience => "High resilience",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Auto => {
                "Starts at low latency (~160 ms) and expands automatically up to 400 ms on \
                 degraded Wi-Fi, then drains smoothly once the link calms down."
            }
            Self::LowLatency => {
                "Fixed ~160 ms target for wired or clean Wi-Fi links where tight lip-sync matters \
                 most."
            }
            Self::HighResilience => {
                "Starts with a deeper ~320 ms cushion (expanding up to 500 ms) to absorb heavy \
                 Wi-Fi stalls without audible drops."
            }
        }
    }

    /// Initial ALSA start threshold in milliseconds.
    pub const fn prefill_ms(self) -> i64 {
        match self {
            Self::Auto | Self::LowLatency => 100,
            Self::HighResilience => 160,
        }
    }

    /// Baseline total buffered audio target (ALSA ring + userspace queue) in ms.
    pub const fn base_target_ms(self) -> u64 {
        match self {
            Self::Auto | Self::LowLatency => 160,
            Self::HighResilience => 320,
        }
    }

    /// Maximum adaptive total buffered audio target in ms.
    pub const fn max_target_ms(self) -> u64 {
        match self {
            Self::Auto => 400,
            Self::LowLatency => 160,
            Self::HighResilience => 500,
        }
    }

    /// Extra burst headroom above `target_ms` before emergency backlog shedding.
    pub const fn backlog_extra_ms(self) -> u64 {
        match self {
            Self::Auto => 160,
            Self::LowLatency => 100,
            Self::HighResilience => 200,
        }
    }

    pub const fn adaptive(self) -> bool {
        !matches!(self, Self::LowLatency)
    }
}
