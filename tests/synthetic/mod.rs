//! Synthetic orbits for closed-form geometry tests.
use astrea_sda_api::models::Satellite;
use astrea_sda_api::repository::{new_satellite, ElementSet, Provenance};
use astrea_sda_api::services::pipeline::calculate_tle_checksum;
use uuid::Uuid;

fn with_checksum(body: String) -> String {
    format!("{body}{}", calculate_tle_checksum(&body))
}

/// Drag-free satellite `id` with TLE epoch 2021-08-27 12:00:00 UTC. `el` is inclination, RAAN,
/// eccentricity, argument of perigee, mean anomaly (deg) and mean motion (rev/day).
pub fn synthetic_sat(id: u32, el: [f64; 6]) -> Satellite {
    let [inc, raan, ecc, argp, ma, n] = el;
    let line_one = with_checksum(format!(
        "1 {id:05}U 21001A   21239.50000000  .00000000  00000-0  00000-0 0  999"
    ));
    let line_two = with_checksum(format!(
        "2 {id:05} {inc:8.4} {raan:8.4} {:07.0} {argp:8.4} {ma:8.4} {n:11.8}    1",
        ecc * 1e7
    ));
    let elements = ElementSet::parse(&line_one, &line_two).expect("a valid synthetic TLE");
    Satellite {
        id: Uuid::from_u128(u128::from(id)),
        ..new_satellite(format!("SAT-{id}"), elements, &Provenance::now("test"))
    }
}
