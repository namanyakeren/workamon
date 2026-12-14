use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::config::{CloudflareApp, Config};
use crate::geoip::{GeoDetails, GeoIp};

#[derive(Debug, Clone, Default)]
pub struct AppTraffic {
    pub name: String,
    pub hostname: String,
    pub requests: u64,
    pub visits: u64,
    pub bandwidth: u64,
    pub status: Vec<(u16, u64)>,
    pub cache: Vec<(String, u64)>,
    pub series: Vec<(i64, f64)>,
    pub clients: Vec<Client>,
    pub clients_available: bool,
    pub clients_partial: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Client {
    pub count: u64,
    pub dimensions: ClientDimension,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientDimension {
    host: String,
    pub ip: Option<String>,
    #[serde(flatten)]
    pub geo: GeoDetails,
}

#[derive(Deserialize)]
struct ApiResponse {
    data: Option<ApiData>,
    errors: Option<Vec<ApiError>>,
}

#[derive(Deserialize)]
struct ApiError {
    message: String,
}

#[derive(Deserialize)]
struct ApiData {
    viewer: Viewer,
}

#[derive(Deserialize)]
struct Viewer {
    zones: Vec<Zone>,
}

#[derive(Deserialize)]
struct Zone {
    #[serde(default)]
    traffic: Vec<TrafficGroup>,
    #[serde(default)]
    statuses: Vec<StatusGroup>,
    #[serde(default)]
    cache: Vec<CacheGroup>,
    #[serde(default)]
    series: Vec<SeriesGroup>,
    #[serde(default)]
    clients: Vec<Client>,
}

#[derive(Deserialize)]
struct SeriesGroup {
    count: u64,
    dimensions: SeriesDimension,
}

#[derive(Deserialize)]
struct SeriesDimension {
    host: String,
    time: String,
}

#[derive(Deserialize)]
struct TrafficGroup {
    count: Option<u64>,
    sum: Option<TrafficSum>,
    dimensions: HostDimension,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrafficSum {
    visits: Option<u64>,
    edge_response_bytes: Option<u64>,
}

#[derive(Deserialize)]
struct StatusGroup {
    count: Option<u64>,
    dimensions: StatusDimension,
}

#[derive(Deserialize)]
struct CacheGroup {
    count: Option<u64>,
    dimensions: CacheDimension,
}

#[derive(Deserialize)]
struct HostDimension {
    host: String,
}

#[derive(Deserialize)]
struct StatusDimension {
    host: String,
    status: u16,
}

#[derive(Deserialize)]
struct CacheDimension {
    host: String,
    status: String,
}

const QUERY: &str = r#"
query WorkamonTraffic($zoneTag: string, $filter: filter) {
  viewer {
    zones(filter: {zoneTag: $zoneTag}) {
      traffic: httpRequestsAdaptiveGroups(
        limit: 1000
        filter: $filter
      ) {
        count
        sum { visits edgeResponseBytes }
        dimensions { host: clientRequestHTTPHost }
      }
      statuses: httpRequestsAdaptiveGroups(
        limit: 1000
        filter: $filter
      ) {
        count
        dimensions { host: clientRequestHTTPHost status: edgeResponseStatus }
      }
      cache: httpRequestsAdaptiveGroups(
        limit: 1000
        filter: $filter
      ) {
        count
        dimensions { host: clientRequestHTTPHost status: cacheStatus }
      }
      series: httpRequestsAdaptiveGroups(limit: 10000, filter: $filter) {
        count
        dimensions { host: clientRequestHTTPHost time: TIME_DIMENSION }
      }
    }
  }
}
"#;

const GROUP_LIMIT: usize = 1000;

const CLIENT_QUERY: &str = r#"
query WorkamonClients($zoneTag: string, $filter: filter) {
  viewer { zones(filter: {zoneTag: $zoneTag}) {
    clients: httpRequestsAdaptiveGroups(limit: 1000, orderBy: [count_DESC], filter: $filter) {
      count
        dimensions {
         host: clientRequestHTTPHost
         ip: clientIP
          country: clientCountryName
          asn: clientAsn
           organization: clientAsnDescription
        }
    }
  } }
}
"#;

const BASIC_CLIENT_QUERY: &str = r#"
query WorkamonClients($zoneTag: string, $filter: filter) {
  viewer { zones(filter: {zoneTag: $zoneTag}) {
    clients: httpRequestsAdaptiveGroups(limit: 1000, orderBy: [count_DESC], filter: $filter) {
      count
      dimensions {
        host: clientRequestHTTPHost
        ip: clientIP
        country: clientCountryName
      }
    }
  } }
}
"#;

fn query(config: &Config, start: DateTime<Utc>, end: DateTime<Utc>, query: &str) -> Result<Zone> {
    let token = config
        .cloudflare_api_token
        .as_deref()
        .context("Cloudflare Analytics belum dikonfigurasi")?;
    let zone_id = config
        .cloudflare_zone_id
        .as_deref()
        .context("Cloudflare Analytics belum dikonfigurasi")?;
    let body = serde_json::json!({
        "query": query,
        "variables": {
            "zoneTag": zone_id,
            "filter": {
                "datetime_geq": start.to_rfc3339_opts(SecondsFormat::Secs, true),
                "datetime_lt": end.to_rfc3339_opts(SecondsFormat::Secs, true),
                "requestSource": "eyeball",
                "clientRequestHTTPHost_in": config.cloudflare_apps.iter().map(|app| &app.hostname).collect::<Vec<_>>()
            },
        }
    });
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(25))
        .redirects(0)
        .build();
    let response: ApiResponse = agent
        .post("https://api.cloudflare.com/client/v4/graphql")
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .send_json(body)
        .context("Gagal menghubungi Cloudflare Analytics API")?
        .into_json()
        .context("Respons Cloudflare Analytics tidak valid")?;

    if let Some(errors) = response.errors.filter(|errors| !errors.is_empty()) {
        bail!(
            "Cloudflare Analytics API: {}",
            errors
                .into_iter()
                .map(|error| error.message)
                .collect::<Vec<_>>()
                .join("; ")
        );
    }
    let zones = response
        .data
        .context("Cloudflare Analytics tidak mengembalikan data")?
        .viewer
        .zones;
    let Some(zone) = zones.into_iter().next() else {
        bail!("Cloudflare tidak menemukan zone; periksa Zone ID dan izin token");
    };

    Ok(zone)
}

fn fetch(
    config: &Config,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    bucket_secs: i64,
    geoip: &GeoIp,
) -> Result<Vec<AppTraffic>> {
    let dimension = match bucket_secs {
        60 => "datetimeMinute",
        3600 => "datetimeHour",
        _ => "date",
    };
    let zone = query(
        config,
        start,
        end,
        &QUERY.replace("TIME_DIMENSION", dimension),
    )?;
    // shortcut: fail on a potentially truncated report, paginate if large zones need this view.
    if [zone.traffic.len(), zone.statuses.len(), zone.cache.len()].contains(&GROUP_LIMIT) {
        bail!("Cloudflare Analytics reached the group limit; select a shorter time range");
    }
    if zone.series.len() >= 10000 {
        bail!("Cloudflare Analytics reached the chart group limit; select a shorter time range");
    }
    let mut report = build_report(&config.cloudflare_apps, zone);
    let clients = query(config, start, end, CLIENT_QUERY).or_else(|error| {
        tracing::warn!("Cloudflare visitor ASN details unavailable, retrying with IP and country only: {error:#}");
        query(config, start, end, BASIC_CLIENT_QUERY)
    });
    match clients {
        Ok(clients) => {
            attach_clients(&mut report, clients.clients);
            geoip.enrich_cloudflare(&mut report);
        }
        Err(error) => tracing::warn!("Cloudflare visitor details unavailable: {error:#}"),
    }
    for app in &mut report {
        let counts: std::collections::BTreeMap<_, _> = app.series.drain(..).collect();
        let first = start.timestamp().div_euclid(bucket_secs) * bucket_secs;
        app.series = (first..end.timestamp())
            .step_by(bucket_secs as usize)
            .map(|time| (time, counts.get(&time).copied().unwrap_or_default()))
            .collect();
        app.series.sort_unstable_by_key(|(time, _)| *time);
    }
    Ok(report)
}

pub async fn fetch_async(
    config: Arc<Config>,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    bucket_secs: i64,
    geoip: Arc<GeoIp>,
) -> Result<Vec<AppTraffic>> {
    tokio::task::spawn_blocking(move || fetch(&config, start, end, bucket_secs, &geoip))
        .await
        .context("Permintaan Cloudflare Analytics gagal")?
}

fn build_report(apps: &[CloudflareApp], zone: Zone) -> Vec<AppTraffic> {
    let mut report_apps: Vec<AppTraffic> = apps
        .iter()
        .map(|app| AppTraffic {
            name: app.name.clone(),
            hostname: app.hostname.clone(),
            ..Default::default()
        })
        .collect();

    for group in zone.traffic {
        if let Some(app) = find_app_mut(&mut report_apps, &group.dimensions.host) {
            app.requests += group.count.unwrap_or_default();
            if let Some(sum) = group.sum {
                app.visits += sum.visits.unwrap_or_default();
                app.bandwidth += sum.edge_response_bytes.unwrap_or_default();
            }
        }
    }
    for group in zone.statuses {
        if let Some(app) = find_app_mut(&mut report_apps, &group.dimensions.host) {
            app.status
                .push((group.dimensions.status, group.count.unwrap_or_default()));
        }
    }
    for group in zone.cache {
        if let Some(app) = find_app_mut(&mut report_apps, &group.dimensions.host) {
            app.cache
                .push((group.dimensions.status, group.count.unwrap_or_default()));
        }
    }
    for group in zone.series {
        let time = DateTime::parse_from_rfc3339(&group.dimensions.time)
            .map(|time| time.timestamp())
            .or_else(|_| {
                NaiveDate::parse_from_str(&group.dimensions.time, "%Y-%m-%d")
                    .map(|date| date.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp())
            });
        if let (Some(app), Ok(time)) =
            (find_app_mut(&mut report_apps, &group.dimensions.host), time)
        {
            app.series.push((time, group.count as f64));
        }
    }

    for app in &mut report_apps {
        app.status.sort_unstable_by_key(|(status, _)| *status);
        app.cache
            .sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    }
    report_apps
}

fn find_app_mut<'a>(apps: &'a mut [AppTraffic], hostname: &str) -> Option<&'a mut AppTraffic> {
    let hostname = hostname.trim_end_matches('.');
    apps.iter_mut()
        .find(|app| app.hostname.eq_ignore_ascii_case(hostname))
}

fn attach_clients(apps: &mut [AppTraffic], clients: Vec<Client>) {
    let partial = clients.len() >= GROUP_LIMIT;
    for app in apps.iter_mut() {
        app.clients_available = true;
        app.clients_partial = partial;
    }
    let mut grouped = std::collections::BTreeMap::<(String, String), Client>::new();
    for client in clients {
        let identity = (
            client.dimensions.host.to_ascii_lowercase(),
            client.dimensions.ip.clone().unwrap_or_default(),
        );
        grouped
            .entry(identity)
            .and_modify(|existing| {
                existing.count = existing.count.saturating_add(client.count);
                merge_geo(&mut existing.dimensions.geo, client.dimensions.geo.clone());
            })
            .or_insert(client);
    }
    for (_, client) in grouped {
        if let Some(app) = find_app_mut(apps, &client.dimensions.host) {
            app.clients.push(client);
        }
    }
    for app in apps {
        app.clients
            .sort_unstable_by(|left, right| right.count.cmp(&left.count));
    }
}

pub fn merge_geo(existing: &mut GeoDetails, next: GeoDetails) {
    existing.country = existing.country.take().or(next.country);
    existing.country_code = existing.country_code.take().or(next.country_code);
    existing.region = existing.region.take().or(next.region);
    existing.city = existing.city.take().or(next.city);
    existing.latitude = existing.latitude.or(next.latitude);
    existing.longitude = existing.longitude.or(next.longitude);
    existing.accuracy_radius = existing.accuracy_radius.or(next.accuracy_radius);
    existing.postal_code = existing.postal_code.take().or(next.postal_code);
    existing.timezone = existing.timezone.take().or(next.timezone);
    existing.continent = existing.continent.take().or(next.continent);
    existing.asn_number = existing.asn_number.or(next.asn_number);
    existing.organization = existing.organization.take().or(next.organization);
    existing.isp = existing.isp.take().or(next.isp);
    existing.device = existing.device.take().or(next.device);
    existing.browser = existing.browser.take().or(next.browser);
    existing.operating_system = existing.operating_system.take().or(next.operating_system);
    existing.referrer_host = existing.referrer_host.take().or(next.referrer_host);
    existing.edge_location = existing.edge_location.take().or(next.edge_location);
    existing.protocol = existing.protocol.take().or(next.protocol);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_traffic_by_configured_hostname_and_ignores_unknown_hosts() {
        let apps = vec![CloudflareApp {
            name: "Blog".into(),
            hostname: "blog.example.com".into(),
            access_log: None,
        }];
        let zone: Zone = serde_json::from_value(serde_json::json!({
            "traffic": [
                {"count": 12, "sum": {"visits": 5, "edgeResponseBytes": 4096}, "dimensions": {"host": "BLOG.example.com."}},
                {"count": 99, "sum": {"visits": 40, "edgeResponseBytes": 100}, "dimensions": {"host": "other.example.com"}}
            ],
            "statuses": [{"count": 2, "dimensions": {"host": "blog.example.com", "status": 404}}],
            "cache": [{"count": 8, "dimensions": {"host": "blog.example.com", "status": "hit"}}],
            "series": [
                {"count": 7, "dimensions": {"host": "blog.example.com", "time": "2026-12-12T00:00:00Z"}},
                {"count": 5, "dimensions": {"host": "blog.example.com", "time": "2026-12-13"}}
            ],
            "clients": [{"count": 2, "dimensions": {"host": "BLOG.example.com.", "ip": "192.0.2.1", "country": "ID", "asn": 64500, "organization": "Example Network"}}]
        }))
        .unwrap();
        assert_eq!(zone.clients[0].dimensions.ip.as_deref(), Some("192.0.2.1"));
        assert_eq!(
            zone.clients[0].dimensions.geo.country.as_deref(),
            Some("ID")
        );
        assert_eq!(zone.clients[0].dimensions.geo.asn_number, Some(64500));
        let clients = zone.clients.clone();
        let mut report = build_report(&apps, zone);
        assert_eq!(report[0].requests, 12);
        assert_eq!(report[0].visits, 5);
        assert_eq!(report[0].bandwidth, 4096);
        assert_eq!(report[0].status, vec![(404, 2)]);
        assert_eq!(report[0].cache, vec![("hit".into(), 8)]);
        assert_eq!(report[0].series[0].1, 7.0);
        assert_eq!(report[0].series[1].0 - report[0].series[0].0, 86400);
        attach_clients(&mut report, clients);
        assert!(report[0].clients_available);
        assert_eq!(report[0].clients.len(), 1);
    }

    #[test]
    fn visitor_queries_use_valid_field_casing_and_basic_fallback() {
        assert!(CLIENT_QUERY.contains("clientAsnDescription"));
        assert!(!CLIENT_QUERY.contains("clientASNDescription"));
        assert!(BASIC_CLIENT_QUERY.contains("clientIP"));
        assert!(BASIC_CLIENT_QUERY.contains("clientCountryName"));
        assert!(!BASIC_CLIENT_QUERY.contains("clientAsn"));
    }
}
