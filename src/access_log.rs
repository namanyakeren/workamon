use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::net::IpAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::geoip::{GeoDetails, GeoIp};
use crate::util;

// shortcut: only the last 16 MiB of the active file, use incremental ingestion for long retention.
const MAX_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Serialize)]
pub struct Traffic {
    requests: u64,
    visitors: usize,
    bandwidth: String,
    statuses: Vec<(u16, u64)>,
    partial: bool,
    skipped: u64,
    pub clients: Vec<Client>,
    pub series: Vec<(i64, f64)>,
}

#[derive(Serialize)]
pub struct Client {
    pub ip: IpAddr,
    pub requests: u64,
    pub bandwidth: String,
    pub geo: GeoDetails,
}

pub fn read(
    path: &Path,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    bucket_secs: i64,
    geoip: &GeoIp,
) -> Result<Traffic> {
    ensure!(bucket_secs > 0, "chart bucket must be positive");
    let chart_start =
        DateTime::from_timestamp(start.timestamp().div_euclid(bucket_secs) * bucket_secs, 0)
            .expect("bucketed timestamp is within the datetime range");
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "access log must be a regular file");
    let size = metadata.len();
    let offset = size.saturating_sub(MAX_BYTES);
    file.seek(SeekFrom::Start(offset.saturating_sub(1)))?;
    let mut reader = BufReader::new(file.take(size - offset.saturating_sub(1)));
    let mut line = Vec::new();
    if offset > 0 {
        reader.read_until(b'\n', &mut line)?;
    }

    let mut requests = 0;
    let mut visitors = BTreeMap::<IpAddr, (u64, u64)>::new();
    let mut series = BTreeMap::new();
    for timestamp in (chart_start.timestamp()..end.timestamp()).step_by(bucket_secs as usize) {
        series.insert(timestamp, 0.0);
    }
    let mut bytes = 0u64;
    let mut statuses = BTreeMap::new();
    let mut partial = offset > 0;
    let mut skipped = 0;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if !line.ends_with(b"\n") {
            partial = true;
            break;
        }
        let text = String::from_utf8_lossy(&line);
        let Some((client, time, status, response_bytes)) = parse(&text) else {
            skipped += 1;
            continue;
        };
        if time < start || time >= end {
            continue;
        }
        requests += 1;
        let visitor = visitors.entry(client.to_canonical()).or_default();
        visitor.0 += 1;
        visitor.1 = visitor.1.saturating_add(response_bytes);
        let bucket = time.timestamp().div_euclid(bucket_secs) * bucket_secs;
        *series.entry(bucket).or_default() += 1.0;
        bytes = bytes.saturating_add(response_bytes);
        *statuses.entry(status).or_insert(0) += 1;
    }

    let mut clients: Vec<_> = visitors
        .iter()
        .map(|(ip, (requests, bytes))| Client {
            ip: *ip,
            requests: *requests,
            bandwidth: util::fmt_bytes(*bytes),
            geo: geoip.lookup(*ip),
        })
        .collect();
    clients.sort_by(|left, right| {
        right
            .requests
            .cmp(&left.requests)
            .then(left.ip.cmp(&right.ip))
    });
    Ok(Traffic {
        requests,
        visitors: visitors.len(),
        bandwidth: util::fmt_bytes(bytes),
        statuses: statuses.into_iter().collect(),
        partial,
        skipped,
        clients,
        series: series.into_iter().collect(),
    })
}

fn parse(line: &str) -> Option<(IpAddr, DateTime<Utc>, u16, u64)> {
    let (prefix, rest) = line.split_once(" [")?;
    let client = prefix.split_ascii_whitespace().next()?.parse().ok()?;
    let (timestamp, request) = rest.split_once("] \"")?;
    let timestamp = DateTime::parse_from_str(timestamp, "%d/%b/%Y:%H:%M:%S %z").ok()?;
    let mut escaped = false;
    let request_end = request.bytes().position(|byte| {
        let closing_quote = byte == b'"' && !escaped;
        escaped = byte == b'\\' && !escaped;
        closing_quote
    })?;
    let mut fields = request.get(request_end + 1..)?.split_ascii_whitespace();
    let status = fields.next()?.parse().ok()?;
    let size = match fields.next()? {
        "-" => 0,
        value => value.parse().ok()?,
    };
    Some((client, timestamp.to_utc(), status, size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregates_clients_and_zero_fills_chart_with_exclusive_end() {
        let path =
            std::env::temp_dir().join(format!("workamon-traffic-{}.log", rand::random::<u64>()));
        let line = |ip: &str, time: &str| {
            format!(
                "{ip} - - [12/Dec/2026:{time} +0000] \"GET / HTTP/1.1\" 200 100 \"-\" \"test\"\n"
            )
        };
        std::fs::write(
            &path,
            [
                line("192.0.2.1", "00:00:00"),
                line("::ffff:192.0.2.1", "00:00:30"),
                line("2001:db8::1", "00:02:00"),
                line("192.0.2.2", "00:03:00"),
                "broken\n".into(),
            ]
            .concat(),
        )
        .unwrap();
        let start = DateTime::parse_from_rfc3339("2026-12-12T00:00:00Z")
            .unwrap()
            .to_utc();
        let data = read(
            &path,
            start,
            start + chrono::Duration::minutes(3),
            60,
            &GeoIp::default(),
        )
        .unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!((data.requests, data.visitors, data.skipped), (3, 2, 1));
        assert_eq!(data.clients[0].requests, 2);
        assert_eq!(data.clients[0].bandwidth, "200 B");
        assert_eq!(
            data.series
                .iter()
                .map(|(_, count)| *count)
                .collect::<Vec<_>>(),
            vec![2.0, 0.0, 1.0]
        );
    }

    #[test]
    fn combined_log_handles_timezone_escaped_quotes_and_empty_body() {
        let (ip, time, status, bytes) = parse(
            r#"2001:db8::1 - - [12/Dec/2026:07:15:00 +0700] "GET /\" 200 99 HTTP/1.1" 304 - "-" "test""#,
        )
        .unwrap();
        assert_eq!(ip.to_string(), "2001:db8::1");
        assert_eq!(time.to_rfc3339(), "2026-12-12T00:15:00+00:00");
        assert_eq!((status, bytes), (304, 0));
        assert!(parse("invalid line").is_none());
    }
}
