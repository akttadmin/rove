//! Roblox web API calls. Public endpoints are called without a cookie; account
//! endpoints send only that account's own cookie, only to *.roblox.com, and
//! through that account's SOCKS5 proxy when it has one (so a cookie is never
//! used from two addresses).
use crate::socks5::{ConnectBridge, ProxyConfig};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

const MAX_BODY: usize = 4 * 1024 * 1024;
const MAX_SAFE_ID: u64 = 9_007_199_254_740_991;
const MAX_PROXIED_CLIENTS: usize = 512;

pub struct Rbx {
    http: reqwest::Client,
    /// One client (and loopback bridge) per distinct proxy URL.
    proxied: Mutex<HashMap<String, reqwest::Client>>,
}

/// An account's identity for a request: its cookie and optional proxy URL.
#[derive(Clone, Copy)]
pub struct As<'a> {
    pub cookie: &'a str,
    pub proxy: Option<&'a str>,
}

#[derive(Serialize)]
pub struct ProxyCheck {
    pub ok: bool,
    pub proxy: String,
    /// Round trip to Roblox through the proxy.
    pub ms: Option<u64>,
    /// Whether the proxy relays UDP (Roblox game traffic needs it).
    pub udp: bool,
    pub error: Option<String>,
}

fn http_is_proxied(proxy: Option<&str>) -> bool {
    proxy.is_some_and(|p| !p.is_empty())
}

fn builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent("Rove-Desktop/0.1")
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(8))
}

#[derive(Serialize, Clone)]
pub struct GameCard {
    pub place_id: u64,
    pub universe_id: Option<u64>,
    pub name: String,
    pub creator: String,
    pub verified: bool,
    pub players: Option<u64>,
    pub approval: Option<f64>,
    pub icon: Option<String>,
}

#[derive(Serialize, Clone)]
pub struct GameDetails {
    pub place_id: u64,
    pub universe_id: u64,
    pub name: String,
    pub description: String,
    pub creator: String,
    pub verified: bool,
    pub playing: u64,
    pub visits: u64,
    pub max_players: u64,
    pub favorites: u64,
    pub approval: Option<f64>,
    pub genre: String,
    pub updated: String,
    pub icon: Option<String>,
    pub thumbnail: Option<String>,
}

#[derive(Serialize, Clone)]
pub struct Server {
    pub id: String,
    pub playing: u64,
    pub max_players: u64,
    pub fps: Option<f64>,
    pub ping: Option<f64>,
}

#[derive(Serialize, Clone)]
pub struct Presence {
    pub user_id: u64,
    /// 0 offline, 1 online, 2 in game, 3 in Studio, 4 invisible.
    pub kind: u64,
    pub location: String,
    pub place_id: Option<u64>,
    pub job_id: Option<String>,
}

impl Rbx {
    pub fn new() -> Self {
        Self {
            http: builder().build().expect("HTTP client"),
            proxied: Mutex::new(HashMap::new()),
        }
    }

    /// The HTTP client for `proxy` (`None` = direct). Errors never fall back
    /// to the direct client.
    fn client(&self, proxy: Option<&str>) -> Result<reqwest::Client, String> {
        let Some(raw) = proxy.filter(|p| !p.is_empty()) else {
            return Ok(self.http.clone());
        };
        let config = ProxyConfig::parse(raw).map_err(|e| format!("This account's proxy is invalid: {e}"))?;
        let key = config.to_url();
        let mut cache = self.proxied.lock().unwrap();
        if let Some(client) = cache.get(&key) {
            return Ok(client.clone());
        }
        if cache.len() >= MAX_PROXIED_CLIENTS {
            return Err("Too many different proxies are in use; restart Rove".into());
        }
        let bridge = ConnectBridge::start(config).map_err(|e| format!("Could not start the proxy bridge: {e}"))?;
        let route = reqwest::Proxy::all(bridge.proxy_url()).map_err(|e| format!("Could not use the proxy: {e}"))?;
        let client = builder().proxy(route).build().map_err(|e| format!("Could not use the proxy: {e}"))?;
        cache.insert(key, client.clone());
        Ok(client)
    }

    /// Reach Roblox through `proxy` and ask it for a UDP relay.
    pub async fn check_proxy(&self, raw: &str) -> ProxyCheck {
        let config = match ProxyConfig::parse(raw) {
            Ok(config) => config,
            Err(e) => {
                return ProxyCheck { ok: false, proxy: String::new(), ms: None, udp: false, error: Some(e.to_string()) }
            }
        };
        let proxy = config.redacted();
        let url = config.to_url();
        let started = Instant::now();
        let reached = self
            .call(reqwest::Method::GET, "https://users.roblox.com/v1/users/1", None, Some(url.as_str()), None)
            .await;
        let ms = started.elapsed().as_millis() as u64;
        let udp = tokio::task::spawn_blocking(move || {
            crate::socks5::udp_associate(&config, crate::socks5::HANDSHAKE_TIMEOUT).is_ok()
        })
        .await
        .unwrap_or(false);
        match reached {
            Ok(_) => ProxyCheck {
                ok: true,
                proxy,
                ms: Some(ms),
                udp,
                error: (!udp).then(|| {
                    "This proxy doesn't relay UDP, so it can sign in but can't carry a game session".to_owned()
                }),
            },
            Err(e) => ProxyCheck { ok: false, proxy, ms: None, udp, error: Some(e) },
        }
    }

    async fn call(
        &self,
        method: reqwest::Method,
        url: &str,
        cookie: Option<&str>,
        proxy: Option<&str>,
        body: Option<&Value>,
    ) -> Result<Value, String> {
        let host_ok = url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h == "roblox.com" || h.ends_with(".roblox.com")))
            .unwrap_or(false);
        if !host_ok {
            return Err("Refusing a request outside roblox.com".into());
        }
        let http = self.client(proxy)?;
        let proxied = http_is_proxied(proxy);
        let mut csrf: Option<String> = None;
        for _ in 0..2 {
            let mut request = http
                .request(method.clone(), url)
                .header("Accept", "application/json");
            if let Some(cookie) = cookie {
                request = request.header("Cookie", format!(".ROBLOSECURITY={cookie}"));
            }
            if let Some(token) = &csrf {
                request = request.header("x-csrf-token", token);
            }
            if let Some(body) = body {
                request = request.json(body);
            }
            let response = request.send().await.map_err(|e| match (e.is_timeout(), proxied) {
                (true, false) => "Roblox did not answer in time".to_owned(),
                (true, true) => "Roblox did not answer in time through this account's proxy".to_owned(),
                (false, false) => "Could not reach Roblox; check your connection".to_owned(),
                (false, true) => "Could not reach Roblox through this account's proxy; check the proxy".to_owned(),
            })?;
            let status = response.status();
            if status.as_u16() == 403 && csrf.is_none() {
                if let Some(token) = response
                    .headers()
                    .get("x-csrf-token")
                    .and_then(|v| v.to_str().ok())
                {
                    csrf = Some(token.to_owned());
                    continue;
                }
            }
            let bytes = response.bytes().await.map_err(|_| "Roblox's reply was interrupted")?;
            if bytes.len() > MAX_BODY {
                return Err("Roblox's reply was too large".into());
            }
            if status.as_u16() == 401 {
                return Err("signed-out".into());
            }
            if status.as_u16() == 429 {
                return Err("Roblox is rate limiting; try again in a moment".into());
            }
            if !status.is_success() {
                return Err(format!("Roblox returned HTTP {}", status.as_u16()));
            }
            return serde_json::from_slice(&bytes).map_err(|_| "Roblox sent an unreadable reply".into());
        }
        Err("Roblox refused the request".into())
    }

    /// A public request: no cookie, direct.
    async fn get(&self, url: &str, cookie: Option<&str>) -> Result<Value, String> {
        debug_assert!(cookie.is_none(), "account requests go through get_as");
        self.call(reqwest::Method::GET, url, None, None, None).await
    }

    async fn post(&self, url: &str, cookie: Option<&str>, body: &Value) -> Result<Value, String> {
        debug_assert!(cookie.is_none(), "account requests go through post_as");
        self.call(reqwest::Method::POST, url, None, None, Some(body)).await
    }

    async fn get_as(&self, url: &str, account: As<'_>) -> Result<Value, String> {
        self.call(reqwest::Method::GET, url, Some(account.cookie), account.proxy, None).await
    }

    async fn post_as(&self, url: &str, account: As<'_>, body: &Value) -> Result<Value, String> {
        self.call(reqwest::Method::POST, url, Some(account.cookie), account.proxy, Some(body)).await
    }

    /// Returns (user id, username, display name), or "signed-out".
    pub async fn authenticated(&self, account: As<'_>) -> Result<(u64, String, String), String> {
        let v = self
            .get_as("https://users.roblox.com/v1/users/authenticated", account)
            .await?;
        let id = v["id"].as_u64().filter(|id| *id > 0).ok_or("Roblox did not return an account")?;
        Ok((
            id,
            v["name"].as_str().unwrap_or_default().to_owned(),
            v["displayName"].as_str().unwrap_or_default().to_owned(),
        ))
    }

    pub async fn robux(&self, account: As<'_>, user_id: u64) -> Option<i64> {
        self.get_as(
            &format!("https://economy.roblox.com/v1/users/{user_id}/currency"),
            account,
        )
        .await
        .ok()?["robux"]
            .as_i64()
    }

    pub async fn presence(&self, account: As<'_>, user_ids: &[u64]) -> Vec<Presence> {
        if user_ids.is_empty() {
            return vec![];
        }
        let Ok(v) = self
            .post_as(
                "https://presence.roblox.com/v1/presence/users",
                account,
                &json!({ "userIds": user_ids }),
            )
            .await
        else {
            return vec![];
        };
        v["userPresences"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| {
                Some(Presence {
                    user_id: p["userId"].as_u64()?,
                    kind: p["userPresenceType"].as_u64().unwrap_or(0),
                    location: p["lastLocation"].as_str().unwrap_or_default().to_owned(),
                    place_id: p["placeId"].as_u64().filter(|id| *id > 0),
                    job_id: p["gameId"].as_str().map(str::to_owned),
                })
            })
            .collect()
    }

    pub async fn headshots(&self, user_ids: &[u64]) -> HashMap<u64, String> {
        let mut out = HashMap::new();
        for chunk in user_ids.chunks(90) {
            let ids: Vec<String> = chunk.iter().map(u64::to_string).collect();
            let url = format!(
                "https://thumbnails.roblox.com/v1/users/avatar-headshot?userIds={}&size=150x150&format=Png&isCircular=false",
                ids.join(",")
            );
            if let Ok(v) = self.get(&url, None).await {
                for row in v["data"].as_array().into_iter().flatten() {
                    if let (Some(id), Some(img)) = (row["targetId"].as_u64(), row["imageUrl"].as_str()) {
                        out.insert(id, img.to_owned());
                    }
                }
            }
        }
        out
    }

    async fn game_icons(&self, universe_ids: &[u64]) -> HashMap<u64, String> {
        let mut out = HashMap::new();
        for chunk in universe_ids.chunks(90) {
            let ids: Vec<String> = chunk.iter().map(u64::to_string).collect();
            let url = format!(
                "https://thumbnails.roblox.com/v1/games/icons?universeIds={}&size=256x256&format=Png&isCircular=false",
                ids.join(",")
            );
            if let Ok(v) = self.get(&url, None).await {
                for row in v["data"].as_array().into_iter().flatten() {
                    if let (Some(id), Some(img)) = (row["targetId"].as_u64(), row["imageUrl"].as_str()) {
                        out.insert(id, img.to_owned());
                    }
                }
            }
        }
        out
    }

    /// Public game search (never sends a cookie).
    pub async fn search(&self, query: &str) -> Result<Vec<GameCard>, String> {
        let query = query.trim();
        if query.is_empty() || query.len() > 200 {
            return Err("Search needs 1–200 characters".into());
        }
        let session = uuid::Uuid::new_v4().to_string();
        let url = url::Url::parse_with_params(
            "https://apis.roblox.com/search-api/omni-search",
            &[("searchQuery", query), ("sessionId", session.as_str()), ("pageType", "all")],
        )
        .map_err(|e| e.to_string())?;
        let v = self.get(url.as_str(), None).await?;
        let mut seen = std::collections::HashSet::new();
        let mut results = Vec::new();
        for group in v["searchResults"].as_array().into_iter().flatten() {
            if group["contentGroupType"] != "Game" {
                continue;
            }
            for row in group["contents"].as_array().into_iter().flatten() {
                let Some(id) = row["rootPlaceId"].as_u64().filter(|id| *id > 0 && *id <= MAX_SAFE_ID) else {
                    continue;
                };
                if row["isSponsored"] == true || !seen.insert(id) {
                    continue;
                }
                let Some(name) = row["name"].as_str() else { continue };
                results.push(GameCard {
                    place_id: id,
                    universe_id: row["universeId"].as_u64().filter(|id| *id > 0),
                    name: name.trim().to_owned(),
                    creator: row["creatorName"].as_str().unwrap_or_default().to_owned(),
                    verified: row["creatorHasVerifiedBadge"] == true,
                    players: row["playerCount"].as_u64(),
                    approval: row["totalUpVotes"].as_u64().zip(row["totalDownVotes"].as_u64()).and_then(
                        |(up, down)| {
                            let total = up as f64 + down as f64;
                            (total > 0.0).then_some(up as f64 / total * 100.0)
                        },
                    ),
                    icon: None,
                });
                if results.len() == 36 {
                    break;
                }
            }
        }
        let universes: Vec<u64> = results.iter().filter_map(|g| g.universe_id).collect();
        let icons = self.game_icons(&universes).await;
        for game in &mut results {
            game.icon = game.universe_id.and_then(|u| icons.get(&u).cloned());
        }
        Ok(results)
    }

    pub async fn universe_of(&self, place_id: u64) -> Result<u64, String> {
        let v = self
            .get(&format!("https://apis.roblox.com/universes/v1/places/{place_id}/universe"), None)
            .await?;
        v["universeId"].as_u64().filter(|id| *id > 0).ok_or_else(|| "That place does not exist".into())
    }

    pub async fn game_details(&self, place_id: u64) -> Result<GameDetails, String> {
        if place_id == 0 || place_id > MAX_SAFE_ID {
            return Err("Place ID is invalid".into());
        }
        let universe = self.universe_of(place_id).await?;
        let games_url = format!("https://games.roblox.com/v1/games?universeIds={universe}");
        let votes_url = format!("https://games.roblox.com/v1/games/votes?universeIds={universe}");
        let thumbs_url = format!("https://thumbnails.roblox.com/v1/games/multiget/thumbnails?universeIds={universe}&countPerUniverse=1&defaults=true&size=768x432&format=Png&isCircular=false");
        let universes = [universe];
        let (games, votes, icons, thumbs) = tokio::join!(
            self.get(&games_url, None),
            self.get(&votes_url, None),
            self.game_icons(&universes),
            self.get(&thumbs_url, None),
        );
        let games = games?;
        let game = games["data"].get(0).ok_or("Roblox has no details for that place")?;
        let approval = votes.ok().and_then(|v| {
            let row = v["data"].get(0)?.clone();
            let up = row["upVotes"].as_f64()?;
            let down = row["downVotes"].as_f64()?;
            (up + down > 0.0).then_some(up / (up + down) * 100.0)
        });
        let thumbnail = thumbs.ok().and_then(|v| {
            v["data"].get(0)?["thumbnails"].get(0)?["imageUrl"].as_str().map(str::to_owned)
        });
        Ok(GameDetails {
            place_id,
            universe_id: universe,
            name: game["name"].as_str().unwrap_or("Untitled").trim().to_owned(),
            description: game["description"].as_str().unwrap_or_default().to_owned(),
            creator: game["creator"]["name"].as_str().unwrap_or_default().to_owned(),
            verified: game["creator"]["hasVerifiedBadge"] == true,
            playing: game["playing"].as_u64().unwrap_or(0),
            visits: game["visits"].as_u64().unwrap_or(0),
            max_players: game["maxPlayers"].as_u64().unwrap_or(0),
            favorites: game["favoritedCount"].as_u64().unwrap_or(0),
            approval,
            genre: game["genre"].as_str().unwrap_or_default().to_owned(),
            updated: game["updated"].as_str().unwrap_or_default().to_owned(),
            icon: icons.get(&universe).cloned(),
            thumbnail,
        })
    }

    pub async fn servers(&self, place_id: u64, cursor: Option<&str>) -> Result<(Vec<Server>, Option<String>), String> {
        let mut url = format!(
            "https://games.roblox.com/v1/games/{place_id}/servers/Public?sortOrder=Desc&excludeFullGames=false&limit=100"
        );
        if let Some(cursor) = cursor.filter(|c| !c.is_empty() && c.len() < 2048) {
            url.push_str("&cursor=");
            url.push_str(&url::form_urlencoded::byte_serialize(cursor.as_bytes()).collect::<String>());
        }
        let v = self.get(&url, None).await?;
        let servers = v["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| {
                Some(Server {
                    id: s["id"].as_str()?.to_owned(),
                    playing: s["playing"].as_u64().unwrap_or(0),
                    max_players: s["maxPlayers"].as_u64().unwrap_or(0),
                    fps: s["fps"].as_f64(),
                    ping: s["ping"].as_f64(),
                })
            })
            .collect();
        Ok((servers, v["nextPageCursor"].as_str().map(str::to_owned)))
    }

    pub async fn user_by_name(&self, name: &str) -> Result<(u64, String, String), String> {
        let v = self
            .post(
                "https://users.roblox.com/v1/usernames/users",
                None,
                &json!({"usernames": [name.trim_start_matches('@')], "excludeBannedUsers": true}),
            )
            .await?;
        let row = v["data"].get(0).ok_or("No Roblox user has that name")?;
        Ok((
            row["id"].as_u64().ok_or("No Roblox user has that name")?,
            row["name"].as_str().unwrap_or_default().to_owned(),
            row["displayName"].as_str().unwrap_or_default().to_owned(),
        ))
    }
}
