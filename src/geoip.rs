use std::net::IpAddr;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GeoDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub city: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latitude: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub longitude: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accuracy_radius: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postal_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continent: Option<String>,
    #[serde(rename = "asn", skip_serializing_if = "Option::is_none")]
    pub asn_number: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isp: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operating_system: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub referrer_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edge_location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
}

pub struct GeoIp {
    cache: Mutex<HashMap<IpAddr, (GeoDetails, std::time::Instant)>>,
    failed: Mutex<HashMap<IpAddr, std::time::Instant>>,
    hourly: Mutex<(std::time::Instant, usize)>,
}

impl Default for GeoIp {
    fn default() -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
            failed: Mutex::new(HashMap::new()),
            hourly: Mutex::new((std::time::Instant::now(), 0)),
        }
    }
}

impl GeoIp {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn lookup(&self, ip: IpAddr) -> GeoDetails {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&ip)
            .map(|(details, _)| details.clone())
            .unwrap_or_default()
    }

    pub fn enrich(&self, ips: impl IntoIterator<Item = IpAddr>) {
        let now = std::time::Instant::now();
        let mut missing: Vec<_> = {
            let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            cache.retain(|_, (_, at)| {
                now.duration_since(*at) < std::time::Duration::from_secs(86_400)
            });
            let mut failed = self.failed.lock().unwrap_or_else(|p| p.into_inner());
            failed.retain(|_, at| now.duration_since(*at) < std::time::Duration::from_secs(3600));
            ips.into_iter()
                .filter(|ip| {
                    is_public(*ip) && !cache.contains_key(ip) && !failed.contains_key(ip)
                })
                .collect::<HashSet<_>>()
                .into_iter()
                .collect()
        };
        missing.sort_unstable();
        let now = std::time::Instant::now();
        let allowed = {
            let mut hourly = self.hourly.lock().unwrap_or_else(|p| p.into_inner());
            if now.duration_since(hourly.0) >= std::time::Duration::from_secs(3600) {
                *hourly = (now, 0);
            }
            let allowed = missing.len().min(400usize.saturating_sub(hourly.1));
            hourly.1 += allowed;
            allowed
        };
        if allowed < missing.len() {
            tracing::warn!("GeoIP API hourly lookup limit reached; some visitor locations will remain empty");
        }

        for batch in missing[..allowed].chunks(100) {
            let response = ureq::post("http://ip-api.com/batch?fields=status,message,country,countryCode,regionName,city,lat,lon,isp,org,as,zip,timezone")
                .timeout(std::time::Duration::from_secs(8))
                .send_json(batch.iter().map(|ip| serde_json::json!({"query": ip.to_string()})).collect::<Vec<_>>());
            let Ok(response) = response else {
                let mut failed = self.failed.lock().unwrap_or_else(|p| p.into_inner());
                failed.extend(batch.iter().map(|ip| (*ip, now)));
                tracing::warn!("GeoIP API lookup failed; visitor locations will be empty until the next refresh");
                continue;
            };
            let Ok(records) = response.into_json::<Vec<ApiLocation>>() else {
                let mut failed = self.failed.lock().unwrap_or_else(|p| p.into_inner());
                failed.extend(batch.iter().map(|ip| (*ip, now)));
                tracing::warn!("GeoIP API returned an invalid response");
                continue;
            };
            let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            let mut failed = self.failed.lock().unwrap_or_else(|p| p.into_inner());
            for (ip, record) in batch.iter().zip(records) {
                if record.status.as_deref() == Some("success") {
                    if cache.len() < 20_000 || cache.contains_key(ip) {
                        cache.insert(*ip, (record.into(), now));
                    }
                } else {
                    failed.insert(*ip, now);
                }
            }
        }
    }

    pub fn enrich_cloudflare(&self, apps: &mut [crate::cloudflare::AppTraffic]) {
        for client in apps.iter_mut().flat_map(|app| &mut app.clients) {
            let Some(ip) = client
                .dimensions
                .ip
                .as_deref()
                .and_then(|ip| ip.parse().ok())
            else {
                continue;
            };
            let lookup = self.lookup(ip);
            let details = &mut client.dimensions.geo;
            crate::cloudflare::merge_geo(details, lookup);
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiLocation {
    status: Option<String>,
    country: Option<String>,
    country_code: Option<String>,
    region_name: Option<String>,
    city: Option<String>,
    lat: Option<f64>,
    lon: Option<f64>,
    isp: Option<String>,
    org: Option<String>,
    #[serde(rename = "as")]
    as_name: Option<String>,
    zip: Option<String>,
    timezone: Option<String>,
}

impl From<ApiLocation> for GeoDetails {
    fn from(location: ApiLocation) -> Self {
        Self {
            country: location.country,
            country_code: location.country_code,
            region: location.region_name,
            city: location.city,
            latitude: location.lat,
            longitude: location.lon,
            postal_code: location.zip,
            timezone: location.timezone,
            organization: location.org.or(location.as_name),
            isp: location.isp,
            ..Self::default()
        }
    }
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !(ip.is_private()
            || ip.is_loopback()
            || ip.is_link_local()
            || ip.is_broadcast()
            || ip.is_documentation()
            || ip.is_unspecified()),
        IpAddr::V6(ip) => !(ip.is_loopback()
            || ip.is_unique_local()
            || ip.is_unicast_link_local()
            || ip.is_unspecified()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_details_serialize_without_empty_geo_fields() {
        let details = GeoDetails {
            country: Some("Indonesia".into()),
            asn_number: Some(64500),
            ..Default::default()
        };
        let value = serde_json::to_value(details).unwrap();
        assert_eq!(value["country"], "Indonesia");
        assert_eq!(value["asn"], 64500);
        assert!(value.get("city").is_none());
    }

    #[test]
    fn private_and_reserved_addresses_are_not_sent_to_the_api() {
        for ip in ["127.0.0.1", "10.0.0.1", "192.168.1.5", "::1", "fc00::1"] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        assert!(is_public("8.8.8.8".parse().unwrap()));
        assert!(is_public("2606:4700:4700::1111".parse().unwrap()));
    }

    #[test]
    fn api_response_maps_location_and_network_fields() {
        let location: ApiLocation = serde_json::from_value(serde_json::json!({
            "status": "success",
            "country": "Indonesia",
            "countryCode": "ID",
            "regionName": "Jakarta",
            "city": "Jakarta",
            "lat": -6.2,
            "lon": 106.8,
            "isp": "Example ISP",
            "org": "Example Network",
            "as": "AS64500 Example Network",
            "zip": "10110",
            "timezone": "Asia/Jakarta"
        })).unwrap();
        let details = GeoDetails::from(location);
        assert_eq!(details.city.as_deref(), Some("Jakarta"));
        assert_eq!(details.isp.as_deref(), Some("Example ISP"));
        assert_eq!(details.latitude, Some(-6.2));
        assert_eq!(details.timezone.as_deref(), Some("Asia/Jakarta"));
    }
}
