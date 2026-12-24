use astrea_sda_api::services::pipeline::calculate_tle_checksum;

/// A line pair with valid checksums. `epoch` is the TLE field, e.g. `21239.50000000`.
pub fn tle_lines(norad: u32, epoch: &str, mean_motion: f64) -> (String, String) {
    let one = format!("1 {norad:05}U 21035A   {epoch}  .00010000  00000-0  10000-3 0  999");
    let two =
        format!("2 {norad:05}  41.4700 120.0000 0005000 100.0000 260.0000 {mean_motion:11.8} 1234");
    let sum = |line: String| format!("{line}{}", calculate_tle_checksum(&line));
    (sum(one), sum(two))
}
