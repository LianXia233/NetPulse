//! 下载内核的纯调度判据（参考 FluxDown 的 path_scheduler 设计，独立实现）。
//!
//! 把「多连接分段下载」建模为字节区间调度：
//! - 按每个分段的稳态速率估计预计完成时间（ECF），把空闲连接派给最慢分段；
//! - 按持有者 / 帮手速率比例均衡切分剩余区间（DEMS），并计入帮手建连开销；
//! - 连接爬坡根据吞吐增益自适应扩缩，避免无收益地增加并发触发 403/429。
//!
//! 本模块只放无状态、可确定性单测的函数；运行时状态由 `download.rs` 持有。

/// 拆分后双方各自至少保留的字节数（尾部微拆分的硬下限）。
pub const MIN_SPLIT_PIECE: u64 = 64 * 1024;
/// 帮手发起新请求到收到首字节的保守建连耗时估计（秒）。
pub const SPLIT_SETUP_SECS: f64 = 0.35;
/// 路径速率 EWMA 的新样本权重（约两窗半衰）。
pub const RATE_EWMA_ALPHA: f64 = 0.5;
/// 扩容所需的吞吐增益门槛：新增连接至少带来 5% 的总吞吐提升才继续加码。
pub const RAMP_MIN_GAIN: f64 = 1.05;

/// 根据当前总吞吐动态计算最小拆分阈值：
/// 低速时更积极拆分，高速时减少无谓的请求/TLS 开销。
pub fn dynamic_min_split_bps(total_bps: f64) -> u64 {
    const MB: f64 = 1024.0 * 1024.0;
    if !(total_bps.is_finite() && total_bps >= MB) {
        512 * 1024
    } else if total_bps < 10.0 * MB {
        1024 * 1024
    } else {
        2 * 1024 * 1024
    }
}

/// 路径速率估计融合一个窗口样本；首个实测样本直接覆盖先验。
pub fn blend_rate(current: f64, sample: f64, first_measurement: bool) -> f64 {
    if first_measurement || !(current.is_finite() && current > 0.0) {
        sample.max(0.0)
    } else {
        (1.0 - RATE_EWMA_ALPHA) * current + RATE_EWMA_ALPHA * sample.max(0.0)
    }
}

/// 预计完成剩余字节所需秒数；速率未知或为 0 → 无穷大。
pub fn completion_secs(remaining: u64, bps: f64) -> f64 {
    if bps.is_finite() && bps > 0.0 {
        remaining as f64 / bps
    } else {
        f64::INFINITY
    }
}

/// 均衡完成拆分：持有者从 `remaining` 字节中保留多少，其余交给帮手。
///
/// 计入帮手建连耗时：`keep = h * (setup * g + R) / (h + g)`，使双方预计
/// 同时完成。此时 `keep = h * (setup * g + R) / (h + g)`，令 `g = helper`、
/// `h = holder`：`keep/h = setup + (R - keep)/g`。
///
/// - 持有者独自完成剩余字节都不比帮手建连快 → 返回 `None`（不值得拆）；
/// - 持有者速率为 0（已停滞）→ 只保留最小片，其余交给帮手；
/// - 任一速率为未知 → 中点（保持旧行为，避免过早武断）。
pub fn balanced_keep(
    remaining: u64,
    holder_bps: Option<f64>,
    helper_bps: Option<f64>,
    setup_secs: f64,
) -> Option<u64> {
    if remaining < 2 {
        return None;
    }
    let half = remaining / 2;
    let piece = MIN_SPLIT_PIECE.min(half);
    let midpoint = || Some(remaining / 2);
    let (Some(h), Some(g)) = (holder_bps, helper_bps) else {
        return midpoint();
    };
    if !(h.is_finite() && g.is_finite()) || h < 0.0 || g < 0.0 {
        return midpoint();
    }
    if h > 0.0
        && setup_secs.is_finite()
        && setup_secs > 0.0
        && completion_secs(remaining, h) <= setup_secs
    {
        return None;
    }
    if g <= 0.0 {
        // 帮手没有可用速率样本，退回对半拆。
        return midpoint();
    }
    let keep = if h <= 0.0 {
        0.0
    } else if setup_secs.is_finite() && setup_secs > 0.0 {
        h * (setup_secs * g + remaining as f64) / (h + g)
    } else {
        remaining as f64 * h / (h + g)
    };
    let lo = piece.max(1);
    let hi = (remaining - lo).max(lo);
    Some((keep as u64).clamp(lo, hi))
}

/// 选择一个分段样本用于接管：按预计完成时间（剩余/速率）挑最慢的，
/// 速率未知时用当前最快连接速率兜底，仍未知则退化为剩余字节最多。
#[derive(Debug, Clone, Copy)]
pub struct ChunkSample {
    pub remaining: u64,
    pub rate_bps: Option<f64>,
}

/// 返回样本中应被优先拆分的下标；不足 `min_remaining` 的分段不参与。
pub fn choose_victim(samples: &[ChunkSample], min_remaining: u64) -> Option<usize> {
    let helper = samples
        .iter()
        .filter_map(|s| s.rate_bps)
        .filter(|r| r.is_finite() && *r > 0.0)
        .max_by(f64::total_cmp);
    let mut best: Option<(usize, f64, u64)> = None;
    for (i, s) in samples.iter().enumerate() {
        if s.remaining == 0 || s.remaining < min_remaining {
            continue;
        }
        let eta = match s.rate_bps.filter(|r| r.is_finite() && *r > 0.0).or(helper) {
            Some(r) => completion_secs(s.remaining, r),
            None => s.remaining as f64,
        };
        let better = match best {
            None => true,
            Some((_, best_eta, best_rem)) => {
                eta > best_eta || (eta == best_eta && s.remaining > best_rem)
            }
        };
        if better {
            best = Some((i, eta, s.remaining));
        }
    }
    best.map(|(i, _, _)| i)
}

/// 连接爬坡：根据两窗总吞吐决定是否加倍并发，无收益则冻结在当前规模。
/// `prev_bps = 0` 表示还没有上一窗样本。
pub fn ramp_next(current: usize, max_conns: usize, prev_bps: f64, curr_bps: f64) -> usize {
    let current = current.max(1).min(max_conns.max(1));
    let max_conns = max_conns.max(1);
    if current >= max_conns {
        return max_conns;
    }
    if prev_bps <= 0.0 {
        return if curr_bps > 0.0 {
            current.saturating_mul(2).min(max_conns)
        } else {
            current
        };
    }
    if curr_bps.is_finite() && curr_bps >= prev_bps * RAMP_MIN_GAIN {
        current.saturating_mul(2).min(max_conns)
    } else {
        current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;

    #[test]
    fn dynamic_split_threshold_tracks_throughput() {
        assert_eq!(dynamic_min_split_bps(0.0), 512 * 1024);
        assert_eq!(dynamic_min_split_bps(100.0 * 1024.0), 512 * 1024);
        assert_eq!(dynamic_min_split_bps(5.0 * 1024.0 * 1024.0), 1024 * 1024);
        assert_eq!(
            dynamic_min_split_bps(50.0 * 1024.0 * 1024.0),
            2 * 1024 * 1024
        );
    }

    #[test]
    fn ewma_first_sample_replaces_prior() {
        assert_eq!(blend_rate(10.0, 100.0, true), 100.0);
        assert!((blend_rate(100.0, 300.0, false) - 200.0).abs() < 1e-9);
        assert_eq!(blend_rate(0.0, 42.0, false), 42.0);
    }

    #[test]
    fn balanced_keep_equalizes_completion_with_setup() {
        let h = MB as f64;
        let g = 3.0 * MB as f64;
        let setup = 0.5;
        let rem = 8 * MB;
        let keep = balanced_keep(rem, Some(h), Some(g), setup).unwrap();
        let holder_t = completion_secs(keep, h);
        let helper_t = setup + completion_secs(rem - keep, g);
        assert!(
            (holder_t - helper_t).abs() < 0.05,
            "holder={holder_t} helper={helper_t}"
        );
    }

    #[test]
    fn balanced_keep_unknown_rates_fall_back_to_midpoint() {
        assert_eq!(balanced_keep(10 * MB, None, Some(1.0), 0.0), Some(5 * MB));
        assert_eq!(balanced_keep(10 * MB, Some(1.0), None, 0.0), Some(5 * MB));
        assert_eq!(balanced_keep(10 * MB, None, None, 0.3), Some(5 * MB));
    }

    #[test]
    fn balanced_keep_stalled_holder_leaves_only_min_piece() {
        let keep = balanced_keep(8 * MB, Some(0.0), Some(MB as f64), 0.35).unwrap();
        assert_eq!(keep, MIN_SPLIT_PIECE);
    }

    #[test]
    fn balanced_keep_skips_tail_shorter_than_setup() {
        // 1 MB/s 持有者下载 100KB 只需 0.1s，小于 0.35s 建连耗时，不应拆分。
        assert_eq!(
            balanced_keep(100 * KB, Some(MB as f64), Some(MB as f64), 0.35),
            None
        );
    }

    #[test]
    fn balanced_keep_never_starves_either_side() {
        let keep = balanced_keep(200 * KB, Some(1e12), Some(1.0), 0.0).unwrap();
        assert!(keep <= 200 * KB - MIN_SPLIT_PIECE);
        let keep = balanced_keep(100 * KB, Some(0.0), Some(1.0), 0.0).unwrap();
        assert_eq!(keep, 50 * KB);
        assert_eq!(balanced_keep(1, Some(1.0), Some(1.0), 0.0), None);
    }

    #[test]
    fn victim_prefers_largest_eta_not_largest_remaining() {
        let samples = [
            ChunkSample {
                remaining: 10 * MB,
                rate_bps: Some(5.0 * MB as f64),
            }, // eta 2s
            ChunkSample {
                remaining: 2 * MB,
                rate_bps: Some(50.0 * KB as f64),
            }, // eta 40s ← 应选它
            ChunkSample {
                remaining: 100 * MB,
                rate_bps: Some(50.0 * MB as f64),
            }, // eta 2s
        ];
        assert_eq!(choose_victim(&samples, 512 * KB), Some(1));
    }

    #[test]
    fn victim_uses_fastest_rate_for_unknown_samples() {
        let samples = [
            ChunkSample {
                remaining: 4 * MB,
                rate_bps: Some(MB as f64),
            }, // eta 4s
            ChunkSample {
                remaining: 8 * MB,
                rate_bps: None,
            }, // 用最快 1MB/s → eta 8s
        ];
        assert_eq!(choose_victim(&samples, 512 * KB), Some(1));
        // 低于最小剩余阈值的分段不参与。
        let tiny = [
            ChunkSample {
                remaining: 100 * KB,
                rate_bps: Some(0.0),
            },
            ChunkSample {
                remaining: 2 * MB,
                rate_bps: Some(MB as f64),
            },
        ];
        assert_eq!(choose_victim(&tiny, 512 * KB), Some(1));
        assert_eq!(
            choose_victim(
                &[ChunkSample {
                    remaining: 0,
                    rate_bps: None
                }],
                0
            ),
            None
        );
    }

    #[test]
    fn ramp_doubles_only_on_throughput_gain() {
        assert_eq!(ramp_next(4, 8, 0.0, 1.0), 8);
        assert_eq!(ramp_next(4, 8, 1.0, 1.10), 8);
        assert_eq!(ramp_next(4, 8, 1.0, 1.02), 4, "无足够增益立即冻结");
        assert_eq!(ramp_next(4, 8, 1.0, 0.5), 4);
        assert_eq!(ramp_next(8, 8, 1.0, 2.0), 8);
        assert_eq!(ramp_next(4, 16, 1.0, 1.2), 8);
        assert_eq!(ramp_next(4, 4, 1.0, 2.0), 4);
        assert_eq!(ramp_next(4, 8, 0.0, 0.0), 4);
    }
}
