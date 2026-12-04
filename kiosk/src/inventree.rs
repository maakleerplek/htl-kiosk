//! The real backend: lookups, stock levels, sale prices, barcode cache and a cached product
//! catalog from InvenTree's REST API. Sales go to the stock app's checkout (core/checkout.py).

use crate::backend::{Backend, CatalogItem, LaserSession, StockLookupError, DEFAULT_MINIMUM, DEFAULT_PRINT_PRICE, DEFAULT_TOOL_PRICE};
use crate::cart::{Cart, Part, Tool};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Catalog, prices and stock are reloaded this often.
const REFRESH: Duration = Duration::from_secs(300);
/// After a failed reload, try again this soon.
const RETRY: Duration = Duration::from_secs(30);
/// How often the laser timer's sessions are read.
const LASER_POLL: Duration = Duration::from_secs(5);
/// How long an unanswered sale keeps its key, like the stock app.
const SALE_KEY_FOR: Duration = Duration::from_secs(300);
/// A barcode that found nothing is not looked up again for this long.
const MISS_TTL: Duration = Duration::from_secs(60);
/// The barcode cache is written to the SD card at most this often.
const CACHE_DEBOUNCE: Duration = Duration::from_secs(10);
/// The last good catalog is written to the SD card at most this often, so a
/// kiosk restarted while InvenTree is down still knows its parts and prices.
const CATALOG_SAVE: Duration = Duration::from_secs(3600);

pub struct InvenTreeConfig {
    pub url: String,
    pub token: String,
    /// Host header override, for reaching the server over Tailscale while
    /// its proxy only answers to the LAN address.
    pub host: Option<String>,
    pub cache_file: PathBuf,
    pub image_dir: PathBuf,
    /// Categories that are never shown in the grid.
    pub hidden_categories: Vec<String>,
    /// 3D-print price per gram for a filament without its own (PRINT_PRICE_PER_GRAM).
    pub print_price: f64,
    /// Least a payment with a 3D print in it costs (PRINT_MINIMUM).
    pub print_minimum: f64,
    /// Machine price per minute when InvenTree has none (LASER_PRICE_PER_MIN, CNC_PRICE_PER_MIN).
    pub laser_price: f64,
    pub cnc_price: f64,
    /// The stock app's laser service (laser timer sessions), LASER_URL. Gets no token.
    pub laser_url: String,
    /// Where sales are booked, CHECKOUT_URL; by default on the same server as LASER_URL. Gets no token.
    pub checkout_url: String,
}

impl InvenTreeConfig {
    pub fn from_env(hidden_categories: Vec<String>) -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let laser_url: String = var("LASER_URL").unwrap_or_else(|| "https://10.72.1.246:8086/laser/api".into()).trim_end_matches('/').into();
        InvenTreeConfig {
            url: var("INVENTREE_URL").unwrap_or_else(|| "http://10.72.1.246".into()).trim_end_matches('/').into(),
            token: var("INVENTREE_TOKEN").unwrap_or_default(),
            host: var("INVENTREE_HOST"),
            cache_file: var("BARCODE_CACHE").unwrap_or_else(|| "barcode_cache.json".into()).into(),
            image_dir: var("IMAGE_CACHE").unwrap_or_else(|| "image_cache".into()).into(),
            hidden_categories,
            print_price: var("PRINT_PRICE_PER_GRAM").and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_PRINT_PRICE),
            print_minimum: var("PRINT_MINIMUM").and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_MINIMUM),
            laser_price: var("LASER_PRICE_PER_MIN").and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_TOOL_PRICE),
            cnc_price: var("CNC_PRICE_PER_MIN").and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_TOOL_PRICE),
            checkout_url: var("CHECKOUT_URL").unwrap_or_else(|| format!("{}/api/checkout/", laser_url.trim_end_matches("/laser/api"))),
            laser_url,
        }
    }
}

/// `barcode_cache.json`, same format as the Python version: barcode ->
/// the essential fields of the part.
struct BarcodeCache {
    path: PathBuf,
    map: HashMap<String, Value>,
    dirty: bool,
    saved: Instant,
}

impl BarcodeCache {
    fn load(path: PathBuf) -> Self {
        let map = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        BarcodeCache { path, map, dirty: false, saved: Instant::now() - CACHE_DEBOUNCE }
    }

    fn get(&self, code: &str) -> Option<Part> {
        serde_json::from_value(self.map.get(code)?.clone()).ok()
    }

    fn set(&mut self, code: &str, part: &Part) {
        let v = serde_json::to_value(part).unwrap_or(Value::Null);
        if self.map.get(code) != Some(&v) {
            self.map.insert(code.to_string(), v);
            self.dirty = true;
        }
    }

    /// Write via a temp file, so a power cut never leaves half a file.
    fn flush(&mut self, force: bool) {
        if !self.dirty || (!force && self.saved.elapsed() < CACHE_DEBOUNCE) {
            return;
        }
        match write_atomic(&self.path, &serde_json::to_vec(&self.map).unwrap_or_default()) {
            Ok(()) => {
                self.dirty = false;
                self.saved = Instant::now();
            }
            Err(e) => eprintln!("[cache] could not write {}: {e}", self.path.display()),
        }
    }
}

/// Write via a temp file, so a power cut never leaves half a file.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("json.tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Catalog {
    items: Vec<CatalogItem>,
    /// Every active part, also those without a sale price.
    parts: HashMap<i64, (Part, String)>,
    /// IPN / barcode (lowercase) -> part pk.
    by_code: HashMap<String, i64>,
    prices: HashMap<i64, f64>,
    /// 3D-print price per gram per filament (parameter "3D-print prijs per gram").
    print_prices: HashMap<i64, f64>,
    /// Least a job costs per machine part (parameter "Minimum", as on the TV).
    minimums: HashMap<i64, f64>,
    /// True after a load from InvenTree; a catalog read from disk stays false.
    #[serde(skip)]
    loaded: bool,
}

impl Catalog {
    fn path(cfg: &InvenTreeConfig) -> PathBuf {
        cfg.cache_file.with_file_name("catalog_cache.json")
    }

    fn load(path: &Path) -> Self {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }
}

struct Shared {
    cfg: InvenTreeConfig,
    agent: ureq::Agent,
    catalog: RwLock<Catalog>,
    cache: Mutex<BarcodeCache>,
    misses: Mutex<HashMap<String, Instant>>,
    category_names: Mutex<HashMap<i64, String>>,
    refresh_now: AtomicBool,
    /// When the catalog was last written to disk (None = not yet this run).
    catalog_saved: Mutex<Option<Instant>>,
    /// Open laser timer sessions, polled every few seconds.
    laser: RwLock<Vec<LaserSession>>,
    sale: Mutex<SaleKey>,
}

pub struct InvenTree {
    sh: Arc<Shared>,
}

/// JSON list endpoints answer either a bare list or `{results: [...]}`.
fn results(v: Value) -> Vec<Value> {
    match v {
        Value::Array(a) => a,
        Value::Object(mut o) => match o.remove("results") {
            Some(Value::Array(a)) => a,
            _ => vec![],
        },
        _ => vec![],
    }
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.parse().ok())
}

/// The cart as core/checkout.py reads it: the server prices and books it.
pub fn cart_json(cart: &Cart) -> Value {
    let items: Vec<Value> = cart.items.iter().map(|(p, qty)| json!({"part": p.pk, "quantity": qty})).collect();
    let prints: Vec<Value> = cart.prints.iter()
        // For an own spool the server writes "Own filament" itself.
        .map(|p| json!({"part": p.part, "material": if p.own { "" } else { p.material.as_str() }, "grams": p.grams, "own": p.own}))
        .collect();
    let machines: Vec<Value> = cart.times.iter()
        .filter(|t| t.sessions.is_empty())
        .map(|t| json!({"tool": t.tool.id(), "minutes": t.minutes}))
        .collect();
    let cuts: Vec<&str> = cart.times.iter().flat_map(|t| &t.sessions).map(|(id, _)| id.as_str()).collect();
    json!({"items": items, "prints": prints, "machines": machines, "cuts": cuts,
           "volunteer": cart.volunteer, "source": "interface-stock"})
}

/// The key of a sale that got no answer yet: the same cart soon after sends it again,
/// so the server returns the first order instead of booking a second one.
#[derive(Default)]
struct SaleKey(Option<(String, String, Instant)>);

impl SaleKey {
    fn key_for(&mut self, cart: &str, now: Instant) -> String {
        match &self.0 {
            Some((c, key, at)) if c == cart && now.duration_since(*at) < SALE_KEY_FOR => key.clone(),
            _ => {
                let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
                let key = format!("kiosk-{nanos:x}");
                self.0 = Some((cart.to_string(), key.clone(), now));
                key
            }
        }
    }
}

const PRINT_PRICE_TEMPLATE: &str = "3D-print prijs per gram";
const MINIMUM_TEMPLATE: &str = "Minimum";
/// Category of the machine parts (htl-tv's INVENTREE_MACHINE_CATEGORY).
const MACHINE_CATEGORY: &str = "machinegebruik";

impl Shared {
    fn get(&self, path_or_url: &str) -> Result<Value, String> {
        let url = if path_or_url.starts_with("http") {
            path_or_url.to_string()
        } else {
            format!("{}{}", self.cfg.url, path_or_url)
        };
        let mut req = self.agent.get(&url).header("Authorization", &format!("Token {}", self.cfg.token));
        if let Some(h) = &self.cfg.host {
            req = req.header("Host", h);
        }
        let mut resp = req.call().map_err(|e| e.to_string())?;
        if resp.status() != 200 {
            return Err(format!("HTTP {}", resp.status()));
        }
        resp.body_mut().read_json().map_err(|e| e.to_string())
    }

    fn post(&self, path: &str, body: &Value, timeout: Duration) -> Result<(u16, Value), String> {
        let mut req = self
            .agent
            .post(format!("{}{}", self.cfg.url, path))
            .header("Authorization", &format!("Token {}", self.cfg.token))
            .config()
            .timeout_global(Some(timeout))
            .build();
        if let Some(h) = &self.cfg.host {
            req = req.header("Host", h);
        }
        let mut resp = req.send_json(body).map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        Ok((status, resp.body_mut().read_json().unwrap_or(Value::Null)))
    }

    /// Follow `next` links: past one page the rest used to be missing.
    fn get_all(&self, path: &str) -> Result<Vec<Value>, String> {
        let mut out = vec![];
        let mut next = Some(path.to_string());
        while let Some(p) = next.take() {
            let v = self.get(&p)?;
            next = v.get("next").and_then(Value::as_str).map(|n| {
                // InvenTree builds `next` from its own Host; keep our base URL.
                n.find("/api/").map_or(n.to_string(), |i| n[i..].to_string())
            });
            out.extend(results(v));
        }
        Ok(out)
    }

    fn part_from(&self, v: &Value) -> Option<Part> {
        let mut p: Part = serde_json::from_value(v.clone()).ok()?;
        if p.category_detail.is_none() {
            if let Some(name) = v.get("category_name").and_then(Value::as_str) {
                p.category_detail = Some(json!({ "name": name }));
            }
        }
        Some(p)
    }

    fn fetch_part(&self, pk: i64) -> Option<Part> {
        self.part_from(&self.get(&format!("/api/part/{pk}/?category_detail=true")).ok()?)
    }

    /// Download a thumbnail once into the image cache.
    fn thumbnail(&self, pk: i64, path: &str) -> Option<PathBuf> {
        // Named after InvenTree's file, so a new photo (a new file name) is downloaded again.
        let base = Path::new(path).file_name().and_then(|e| e.to_str()).unwrap_or("image.png");
        let file = self.cfg.image_dir.join(format!("part_{pk}_{base}"));
        if file.exists() {
            return Some(file);
        }
        let url = if path.starts_with('/') { format!("{}{}", self.cfg.url, path) } else { path.to_string() };
        let mut req = self.agent.get(&url).header("Authorization", &format!("Token {}", self.cfg.token));
        if let Some(h) = &self.cfg.host {
            req = req.header("Host", h);
        }
        let bytes = req.call().ok().filter(|r| r.status() == 200)?.body_mut().read_to_vec().ok()?;
        if bytes.is_empty() {
            return None;
        }
        std::fs::create_dir_all(&self.cfg.image_dir).ok()?;
        let tmp = file.with_extension("tmp");
        std::fs::write(&tmp, bytes).ok()?;
        std::fs::rename(&tmp, &file).ok()?;
        Some(file)
    }

    /// Reload sale prices and the part list. Keeps the old data on failure.
    fn refresh(&self) -> Result<(), String> {
        // Cheapest-quantity sale price break per part, as refresh_sale_prices did.
        let mut best: HashMap<i64, (f64, f64)> = HashMap::new();
        for b in self.get_all("/api/pricing/sale-price/?limit=500")? {
            let (Some(part), Some(qty), Some(price)) =
                (b.get("part").and_then(Value::as_i64), b.get("quantity").and_then(num), b.get("price").and_then(num))
            else {
                continue;
            };
            if best.get(&part).is_none_or(|(q, _)| qty < *q) {
                best.insert(part, (qty, price));
            }
        }
        let prices: HashMap<i64, f64> = best.into_iter().map(|(k, (_, p))| (k, p)).collect();

        let parameter = |template| {
            self.parameter_values(template).unwrap_or_else(|e| {
                eprintln!("[inventree] parameter {template}: {e}");
                HashMap::new()
            })
        };
        let (print_prices, minimums) = (parameter(PRINT_PRICE_TEMPLATE), parameter(MINIMUM_TEMPLATE));
        let mut cat = Catalog { prices, print_prices, minimums, loaded: true, ..Default::default() };
        for v in self.get_all("/api/part/?active=true&limit=500")? {
            let Some(part) = self.part_from(&v) else { continue };
            let category = v
                .get("category_name")
                .and_then(Value::as_str)
                .unwrap_or("uncategorized")
                .to_lowercase();
            for code in [v.get("IPN"), v.get("barcode")].into_iter().flatten().filter_map(Value::as_str) {
                if !code.is_empty() {
                    cat.by_code.insert(code.to_lowercase(), part.pk);
                }
            }
            if let Some(&price) = cat.prices.get(&part.pk) {
                if !self.cfg.hidden_categories.contains(&category) {
                    let image = part
                        .thumbnail
                        .as_deref()
                        .or(part.image.as_deref())
                        .and_then(|p| self.thumbnail(part.pk, p));
                    cat.items.push(CatalogItem {
                        part: part.clone(),
                        category: category.clone(),
                        price,
                        stock: v.get("in_stock").and_then(num).unwrap_or(0.0),
                        image,
                    });
                }
            }
            cat.parts.insert(part.pk, (part, category));
        }
        cat.items.sort_by(|a, b| (&a.category, &a.part.name).cmp(&(&b.category, &b.part.name)));
        eprintln!("[inventree] {} parts, {} for sale", cat.parts.len(), cat.items.len());
        let mut saved = self.catalog_saved.lock().unwrap();
        if saved.is_none_or(|t| t.elapsed() >= CATALOG_SAVE) {
            match serde_json::to_vec(&cat).map_err(std::io::Error::from).and_then(|b| write_atomic(&Catalog::path(&self.cfg), &b)) {
                Ok(()) => *saved = Some(Instant::now()),
                Err(e) => eprintln!("[cache] could not write the catalog: {e}"),
            }
        }
        *self.catalog.write().unwrap() = cat;
        Ok(())
    }

    /// Part pk -> the positive number in a part parameter, by template name
    /// ("3D-print prijs per gram", "Minimum").
    fn parameter_values(&self, name: &str) -> Result<HashMap<i64, f64>, String> {
        let templates = results(self.get(&format!("/api/parameter/template/?search={}", name.replace(' ', "%20")))?);
        let Some(template) = templates
            .iter()
            .find(|t| t.get("name").and_then(Value::as_str) == Some(name))
            .and_then(|t| t.get("pk")?.as_i64())
        else {
            return Ok(HashMap::new());
        };
        Ok(self
            .get_all(&format!("/api/parameter/?model_type=part.part&template={template}&limit=500"))?
            .into_iter()
            .filter_map(|r| {
                let price: f64 = r.get("data")?.as_str()?.replace(',', ".").trim().parse().ok()?;
                (price > 0.0).then_some((r.get("model_id")?.as_i64()?, price))
            })
            .collect())
    }

    /// Book 3D prints and machine time as one sales order of extra lines: reference "3D printing",
    /// the filament as description, grams × price per gram. The stock app
    /// books them the same way, so the analytics see both.
    /// Read the open sessions with time that are not in a web checkout.
    fn poll_laser(&self) {
        let Ok(mut resp) = self.agent.get(format!("{}/sessions", self.cfg.laser_url)).call() else { return };
        let Ok(v) = resp.body_mut().read_json::<Value>() else { return };
        let sessions: Vec<LaserSession> = v
            .get("sessions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|s| s.get("checkout_at").is_none_or(Value::is_null))
            .filter_map(|s| {
                let id = s.get("id")?.as_str()?.to_string();
                let minutes = s.get("minutes")?.as_u64()? as u32;
                let seconds = s.get("total_time")?.as_f64()?;
                let name = s.get("name")?.as_str()?.to_string();
                let started = s.get("created").and_then(Value::as_str).and_then(|c| c.get(11..16)).unwrap_or("").to_string();
                let has_preview = s.get("has_preview").is_some_and(|v| v.as_u64() == Some(1) || v.as_bool() == Some(true));
                let preview = if has_preview { self.cut_preview(&id) } else { None };
                (minutes > 0).then_some(LaserSession { id, name, minutes, seconds, started, preview })
            })
            .collect();
        // The image cache is RAM on this Pi (overlay): drop previews of cuts that are gone.
        if let Ok(files) = std::fs::read_dir(&self.cfg.image_dir) {
            for file in files.flatten() {
                let name = file.file_name().to_string_lossy().into_owned();
                let Some(id) = name.strip_prefix("cut_").and_then(|n| n.strip_suffix(".png")) else { continue };
                if !sessions.iter().any(|s: &LaserSession| s.id == id) {
                    let _ = std::fs::remove_file(file.path());
                }
            }
        }
        *self.laser.write().unwrap() = sessions;
    }

    /// Download a cut's LightBurn picture once into the image cache; it never changes.
    fn cut_preview(&self, id: &str) -> Option<PathBuf> {
        if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return None;   // the id ends up in a file name
        }
        let file = self.cfg.image_dir.join(format!("cut_{id}.png"));
        if file.exists() {
            return Some(file);
        }
        let mut resp = self.agent.get(format!("{}/sessions/{id}/preview", self.cfg.laser_url)).call().ok().filter(|r| r.status() == 200)?;
        let bytes = resp.body_mut().read_to_vec().ok()?;
        std::fs::create_dir_all(&self.cfg.image_dir).ok()?;
        let tmp = file.with_extension("tmp");
        std::fs::write(&tmp, bytes).ok()?;
        std::fs::rename(&tmp, &file).ok()?;
        Some(file)
    }

    /// (stock item pk, quantity) of every in-stock item of a part.
    fn stock_items(&self, part_pk: i64) -> Result<Vec<(i64, f64)>, StockLookupError> {
        let v = self
            .get(&format!("/api/stock/?part={part_pk}&in_stock=true"))
            .map_err(|_| StockLookupError)?;
        Ok(results(v)
            .into_iter()
            .filter_map(|s| Some((s.get("pk")?.as_i64()?, s.get("quantity").and_then(num).unwrap_or(0.0))))
            .filter(|s| s.1 > 0.0)
            .collect())
    }

    /// `/api/barcode/`, then the fallbacks of the Python version in
    /// parallel: part barcode / IPN in three letter cases, stock barcode.
    fn lookup_remote(&self, code: &str) -> Option<Part> {
        if let Ok((200, res)) = self.post("/api/barcode/", &json!({ "barcode": code }), Duration::from_secs(5)) {
            let from = |obj: &Value| -> Option<Part> {
                let inst = obj.get("instance").filter(|i| i.is_object()).unwrap_or(obj);
                inst.get("part_detail")
                    .and_then(|d| self.part_from(d))
                    .or_else(|| inst.get("part").and_then(Value::as_i64).and_then(|pk| self.fetch_part(pk)))
                    .or_else(|| inst.get("name").and_then(|_| self.part_from(inst)))
            };
            if let Some(s) = res.get("stockitem") {
                if let Some(p) = from(s) {
                    return Some(p);
                }
            } else if let Some(p) = res.get("part") {
                if let Some(p) = from(p).or_else(|| p.as_i64().and_then(|pk| self.fetch_part(pk))) {
                    return Some(p);
                }
            }
        }

        let mut variants = vec![code.to_string(), code.to_lowercase(), code.to_uppercase()];
        variants.dedup();
        std::thread::scope(|s| {
            let mut tasks = vec![];
            for v in &variants {
                tasks.push(s.spawn(move || {
                    let enc = urlencode(v);
                    let found = self.get(&format!("/api/part/?barcode={enc}&category_detail=true&limit=5")).ok()?;
                    results(found).into_iter().find(|p| {
                        [p.get("barcode"), p.get("IPN")]
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .any(|c| c.eq_ignore_ascii_case(v))
                    })
                }));
                tasks.push(s.spawn(move || {
                    let enc = urlencode(v);
                    let found = self.get(&format!("/api/part/?IPN={enc}&category_detail=true&limit=5")).ok()?;
                    results(found)
                        .into_iter()
                        .find(|p| p.get("IPN").and_then(Value::as_str).is_some_and(|c| c.eq_ignore_ascii_case(v)))
                }));
            }
            let stock_task = s.spawn(move || -> Option<Part> {
                let enc = urlencode(code);
                let found = self.get(&format!("/api/stock/?barcode={enc}&part_detail=true&limit=5")).ok()?;
                let item = results(found)
                    .into_iter()
                    .find(|i| i.get("barcode").and_then(Value::as_str) == Some(code))?;
                item.get("part_detail")
                    .and_then(|d| self.part_from(d))
                    .or_else(|| self.fetch_part(item.get("part")?.as_i64()?))
            });
            tasks
                .into_iter()
                .filter_map(|t| t.join().ok().flatten())
                .find_map(|v| self.part_from(&v))
                .or_else(|| stock_task.join().ok().flatten())
        })
    }

}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

impl InvenTree {
    /// Connects lazily: the catalog loads in the background, so the UI
    /// comes up even while InvenTree is unreachable.
    pub fn start(cfg: InvenTreeConfig) -> Self {
        let tls = ureq::tls::TlsConfig::builder().disable_verification(true).build();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .http_status_as_error(false)
            .tls_config(tls)
            .build()
            .into();
        let cache = Mutex::new(BarcodeCache::load(cfg.cache_file.clone()));
        let catalog = RwLock::new(Catalog::load(&Catalog::path(&cfg)));
        let sh = Arc::new(Shared {
            cfg,
            agent,
            catalog,
            cache,
            misses: Default::default(),
            category_names: Default::default(),
            refresh_now: AtomicBool::new(true),
            catalog_saved: Default::default(),
            laser: Default::default(),
            sale: Default::default(),
        });
        let bg = sh.clone();
        let laser = sh.clone();
        std::thread::spawn(move || loop {
            laser.poll_laser();
            std::thread::sleep(LASER_POLL);
        });
        std::thread::spawn(move || {
            let mut next = Instant::now();
            loop {
                if bg.refresh_now.swap(false, Ordering::Relaxed) || Instant::now() >= next {
                    next = match bg.refresh() {
                        Ok(()) => Instant::now() + REFRESH,
                        Err(e) => {
                            eprintln!("[inventree] refresh failed: {e}");
                            Instant::now() + RETRY
                        }
                    };
                }
                bg.cache.lock().unwrap().flush(false);
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        InvenTree { sh }
    }

    /// Wait until the first catalog load finished (or failed), for --check.
    pub fn wait_loaded(&self, max: Duration) -> bool {
        let t = Instant::now();
        while t.elapsed() < max {
            if self.sh.catalog.read().unwrap().loaded {
                return true;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        false
    }

    pub fn flush_cache(&self) {
        self.sh.cache.lock().unwrap().flush(true);
    }
}

impl Backend for InvenTree {
    fn catalog(&self) -> Vec<CatalogItem> {
        self.sh.catalog.read().unwrap().items.clone()
    }

    fn part(&self, pk: i64) -> Option<Part> {
        let known = self.sh.catalog.read().unwrap().parts.get(&pk).map(|(p, _)| p.clone());
        known.or_else(|| self.sh.fetch_part(pk))
    }

    fn lookup(&self, barcode: &str) -> Option<Part> {
        let sh = &self.sh;
        // The catalog (reloaded every 5 min) wins over the cache: a code that
        // moved to another part stayed on the old one forever otherwise.
        let in_catalog = {
            let cat = sh.catalog.read().unwrap();
            cat.by_code
                .get(&barcode.to_lowercase())
                .and_then(|pk| cat.parts.get(pk))
                .map(|(p, _)| p.clone())
        };
        if let Some(p) = in_catalog {
            sh.cache.lock().unwrap().set(barcode, &p);
            return Some(p);
        }
        // Not in the catalog: the cache only when the catalog never loaded
        // (InvenTree unreachable since start), else ask InvenTree.
        if !sh.catalog.read().unwrap().loaded {
            if let Some(p) = sh.cache.lock().unwrap().get(barcode) {
                return Some(p);
            }
        }
        if sh.cfg.token.is_empty() {
            return None;
        }
        if sh.misses.lock().unwrap().get(barcode).is_some_and(|t| t.elapsed() < MISS_TTL) {
            return None;
        }
        match sh.lookup_remote(barcode) {
            Some(p) => {
                sh.cache.lock().unwrap().set(barcode, &p);
                Some(p)
            }
            None => {
                let mut m = sh.misses.lock().unwrap();
                if m.len() > 200 {
                    m.clear();
                }
                m.insert(barcode.to_string(), Instant::now());
                None
            }
        }
    }

    fn stock(&self, part_pk: i64) -> Result<f64, StockLookupError> {
        Ok(self.sh.stock_items(part_pk)?.iter().map(|s| s.1).sum())
    }

    /// No fallback to pricing_min/max on purpose: those are cost figures,
    /// and quietly charging the supplier cost is worse than an obvious 0.
    fn price(&self, part: &Part) -> f64 {
        match self.sh.catalog.read().unwrap().prices.get(&part.pk) {
            Some(p) => *p,
            None => {
                eprintln!("[inventree] no sale price for part {} ({})", part.pk, part.name);
                0.0
            }
        }
    }

    fn category(&self, part: &Part) -> String {
        if let Some((_, c)) = self.sh.catalog.read().unwrap().parts.get(&part.pk) {
            return c.clone();
        }
        if let Some(n) = part.category_name() {
            return n;
        }
        let Some(cpk) = part.category else { return "uncategorized".into() };
        if let Some(n) = self.sh.category_names.lock().unwrap().get(&cpk) {
            return n.clone();
        }
        match self.sh.get(&format!("/api/part/category/{cpk}/")).ok().and_then(|v| Some(v.get("name")?.as_str()?.to_lowercase())) {
            Some(n) => {
                self.sh.category_names.lock().unwrap().insert(cpk, n.clone());
                n
            }
            None => "uncategorized".into(),
        }
    }

    fn print_price(&self, part: &Part) -> f64 {
        self.sh.catalog.read().unwrap().print_prices.get(&part.pk).copied().unwrap_or(self.sh.cfg.print_price)
    }

    fn print_minimum(&self) -> f64 {
        self.sh.cfg.print_minimum
    }

    fn laser_sessions(&self) -> Vec<LaserSession> {
        self.sh.laser.read().unwrap().clone()
    }

    /// From the machine's part in InvenTree (sale price + "Minimum"), like the TV's price list.
    fn tool_rate(&self, tool: Tool) -> (f64, f64) {
        let fallback = match tool {
            Tool::Laser => self.sh.cfg.laser_price,
            Tool::Cnc => self.sh.cfg.cnc_price,
        };
        let cat = self.sh.catalog.read().unwrap();
        let pk = cat
            .parts
            .values()
            .find(|(p, c)| c == MACHINE_CATEGORY && p.name.eq_ignore_ascii_case(tool.part_name()))
            .map(|(p, _)| p.pk);
        let per_minute = pk.and_then(|pk| cat.prices.get(&pk)).copied().unwrap_or(fallback);
        (per_minute, pk.and_then(|pk| cat.minimums.get(&pk)).copied().unwrap_or(0.0))
    }

    fn checkout(&self, cart: &Cart) -> Result<Option<f64>, String> {
        let sh = &self.sh;
        // The server sells what InvenTree thinks is gone (it shows the difference there);
        // at the till an empty shelf is refused instead.
        for (part, qty) in &cart.items {
            let available = self.stock(part.pk).map_err(|_| "Cannot reach InvenTree to verify stock".to_string())?;
            if available <= 0.0 {
                return Err(format!("{} is out of stock", part.name));
            }
            if available < *qty as f64 {
                return Err(format!("Only {}x {} left", available as u32, part.name));
            }
        }
        let mut body = cart_json(cart);
        let cart_text = body.to_string();
        body["key"] = json!(sh.sale.lock().unwrap().key_for(&cart_text, Instant::now()));
        // The server waits up to 30 s for InvenTree to ship the products.
        let mut resp = sh
            .agent
            .post(&sh.cfg.checkout_url)
            .config()
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .send_json(&body)
            .map_err(|e| {
                eprintln!("[checkout] {e}");
                "No answer from the checkout server. Tap CHECKOUT again: it will not book twice.".to_string()
            })?;
        let status = resp.status().as_u16();
        let answer: Value = resp.body_mut().read_json().unwrap_or(Value::Null);
        if status != 200 {
            return Err(answer.get("error").and_then(Value::as_str).map_or_else(|| format!("Checkout server error {status}"), String::from));
        }
        sh.sale.lock().unwrap().0 = None;
        if let Some(w) = answer.get("warning").and_then(Value::as_str) {
            eprintln!("[checkout] {w}");
        }
        // Paid cuts leave the screen now, not at the next poll.
        sh.laser.write().unwrap().retain(|s| !cart.times.iter().any(|t| t.sessions.iter().any(|(id, _)| *id == s.id)));
        // Show the new stock levels in the grid soon.
        sh.refresh_now.store(true, Ordering::Relaxed);
        Ok(answer.pointer("/bill/total").and_then(num))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cart::{Print, ToolTime};

    #[test]
    fn the_cart_goes_to_the_checkout_server_as_it_reads_it() {
        let job = ToolTime { tool: Tool::Cnc, minutes: 4, per_minute: 0.5, minimum: 5.0, sessions: vec![], seconds: 0.0 };
        let cuts = ToolTime { tool: Tool::Laser, sessions: vec![("s1".into(), "Cut 14:32".into()), ("s2".into(), "Cut 14:50".into())], ..job.clone() };
        let print = |part, own, material: &str| Print { material: material.into(), part, own, grams: 20, per_gram: 0.1, minimum: 5.0 };
        let cart = Cart {
            items: vec![(Part { pk: 8, ..Default::default() }, 2)],
            prints: vec![print(Some(9), false, "PLA"), print(None, true, "Own filament")],
            times: vec![job, cuts],
            volunteer: true,
        };
        assert_eq!(
            cart_json(&cart),
            json!({"items": [{"part": 8, "quantity": 2}],
                   "prints": [{"part": 9, "material": "PLA", "grams": 20, "own": false},
                              {"part": null, "material": "", "grams": 20, "own": true}],
                   "machines": [{"tool": "cnc", "minutes": 4}], "cuts": ["s1", "s2"],
                   "volunteer": true, "source": "interface-stock"})
        );
    }

    #[test]
    fn a_retry_keeps_its_key_a_new_sale_does_not() {
        let (mut k, t) = (SaleKey::default(), Instant::now());
        let first = k.key_for("cola", t);
        assert!(first.len() >= 8);
        assert_eq!(k.key_for("cola", t + Duration::from_secs(10)), first);
        let other = k.key_for("mate", t);
        assert_ne!(other, first);
        assert_ne!(k.key_for("mate", t + SALE_KEY_FOR), other);
    }

    #[test]
    fn a_failed_sale_retries_with_the_same_key_and_the_total_is_the_servers() {
        use std::io::{BufRead, BufReader, Read, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/checkout/", server.local_addr().unwrap());
        let seen = std::thread::spawn(move || {
            [("502 Bad Gateway", r#"{"error":"The sale was not booked: down"}"#), ("200 OK", r#"{"reference":"SO-1","warning":null,"bill":{"total":5.0}}"#)]
                .map(|(status, answer)| {
                    let mut conn = BufReader::new(server.accept().unwrap().0);
                    let (mut line, mut length) = (String::new(), 0);
                    while conn.read_line(&mut line).unwrap() > 2 {
                        if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            length = n.trim().parse().unwrap();
                        }
                        line.clear();
                    }
                    let mut body = vec![0; length];
                    conn.read_exact(&mut body).unwrap();
                    write!(conn.get_mut(), "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}", answer.len()).unwrap();
                    serde_json::from_slice::<Value>(&body).unwrap()
                })
        });
        let dir = std::env::temp_dir().join(format!("kiosk-sale-{}", std::process::id()));
        let mut cfg = InvenTreeConfig::from_env(vec![]);
        (cfg.url, cfg.laser_url, cfg.checkout_url) = ("http://127.0.0.1:9".into(), "http://127.0.0.1:9".into(), url);
        (cfg.cache_file, cfg.image_dir) = (dir.join("barcode_cache.json"), dir.join("img"));
        let it = InvenTree::start(cfg);
        let job = ToolTime { tool: Tool::Cnc, minutes: 4, per_minute: 0.5, minimum: 5.0, sessions: vec![], seconds: 0.0 };
        let cart = Cart { times: vec![job], ..Default::default() };
        assert_eq!(it.checkout(&cart), Err("The sale was not booked: down".into()));
        assert_eq!(it.checkout(&cart), Ok(Some(5.0)));
        let [first, second] = seen.join().unwrap();
        assert_eq!(first["key"], second["key"]);
        assert_eq!(first["machines"][0]["minutes"], 4);
    }

    #[test]
    fn list_or_paged_results() {
        assert_eq!(results(json!([1, 2])).len(), 2);
        assert_eq!(results(json!({"count": 1, "results": [1]})).len(), 1);
        assert!(results(json!({"detail": "nope"})).is_empty());
    }

    #[test]
    fn catalog_roundtrips_without_loaded() {
        let dir = std::env::temp_dir().join(format!("kiosk-cat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("catalog_cache.json");
        let mut cat = Catalog { loaded: true, ..Default::default() };
        cat.prices.insert(7, 1.5);
        write_atomic(&path, &serde_json::to_vec(&cat).unwrap()).unwrap();
        let back = Catalog::load(&path);
        assert_eq!(back.prices.get(&7), Some(&1.5));
        assert!(!back.loaded);
        assert!(Catalog::load(&dir.join("missing.json")).prices.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reads_python_cache_entries() {
        let dir = std::env::temp_dir().join(format!("kiosk-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("barcode_cache.json");
        std::fs::write(
            &path,
            r#"{"5000112545326": {"pk": 8, "name": "Coca Cola", "pricing_min": "1.0", "pricing_max": null,
                "sell_price": null, "thumbnail": "/media/x.png", "image": null,
                "category_detail": null, "category": 2, "_stock_item_pk": 41}}"#,
        )
        .unwrap();
        let mut c = BarcodeCache::load(path.clone());
        let p = c.get("5000112545326").unwrap();
        assert_eq!((p.pk, p.name.as_str()), (8, "Coca Cola"));
        c.set("NEW", &p);
        c.flush(true);
        let again = BarcodeCache::load(path);
        assert!(again.get("NEW").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn urlencode_keeps_ipn_chars() {
        assert_eq!(urlencode("FIL-PLA_DBLU.1"), "FIL-PLA_DBLU.1");
        assert_eq!(urlencode("a b&c"), "a%20b%26c");
    }
}
