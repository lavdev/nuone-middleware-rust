/// Token format consumed by the legacy download endpoint.
pub fn day_code(day: u32, month: u32) -> String {
    let prefix = day % 2 + month % 3;
    let input = prefix * 10_000 + day * 100 + month;
    let hex = format!("{:X}", (f64::from(input).ln() * 10_000_000.0) as u32);
    hex.get(1..)
        .filter(|suffix| !suffix.is_empty())
        .unwrap_or(&hex)
        .chars()
        .map(|ch| match ch {
            'A'..='F' => (b'1' + (ch as u8 - b'A')) as char,
            _ => ch,
        })
        .collect()
}
