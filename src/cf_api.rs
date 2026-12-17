//! Cloudflare API 客户端：账户、隧道状态、隧道 ingress 路由、DNS CNAME。
//!
//! 所需 API 令牌权限：
//!   - 账户 · Cloudflare Tunnel · 编辑
//!   - 账户 · 账户设置 · 读取（用于列出账户）
//!   - 区域 · 区域 · 读取 / 区域 · DNS · 编辑（用于自动创建/删除 CNAME）

use std::time::Duration;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};

const BASE: &str = "https://api.cloudflare.com/client/v4";

#[derive(Clone)]
pub struct CfClient {
    token: String,
    agent: ureq::Agent,
}

#[derive(Deserialize)]
struct Envelope<T> {
    success: bool,
    #[serde(default)]
    errors: Vec<CfError>,
    result: Option<T>,
}

#[derive(Deserialize, Debug)]
struct CfError {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Account {
    pub id: String,
    pub name: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct Connection {
    #[serde(default)]
    pub colo_name: String,
    #[serde(default)]
    pub origin_ip: String,
    #[serde(default)]
    pub opened_at: String,
    #[serde(default)]
    pub client_version: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub is_pending_reconnect: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct Tunnel {
    pub id: String,
    pub name: String,
    /// inactive / degraded / healthy / down
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub connections: Vec<Connection>,
    #[serde(default)]
    pub conns_active_at: Option<String>,
    #[serde(default)]
    pub conns_inactive_at: Option<String>,
    #[serde(default)]
    pub tun_type: String,
}

/// 一条 ingress 规则。未知字段（如 originRequest）原样保留。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct IngressRule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub service: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// 远程托管的隧道配置。`raw` 保留完整原始 config，保存时只替换 ingress。
#[derive(Debug, Clone)]
pub struct TunnelConfig {
    pub version: i64,
    pub source: String,
    pub raw: Value,
    pub ingress: Vec<IngressRule>,
}

impl TunnelConfig {
    /// 普通规则（不含最后的兜底规则）
    pub fn routes(&self) -> &[IngressRule] {
        match self.ingress.last() {
            Some(r) if r.hostname.is_none() && r.path.is_none() => {
                &self.ingress[..self.ingress.len() - 1]
            }
            _ => &self.ingress,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Zone {
    pub id: String,
    pub name: String,
    /// active / pending / ...
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, Deserialize)]
struct DnsRecord {
    id: String,
    #[serde(rename = "type")]
    rtype: String,
    content: String,
}

pub fn tunnel_cname_target(tunnel_id: &str) -> String {
    format!("{tunnel_id}.cfargotunnel.com")
}

impl CfClient {
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            agent: ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(20))
                .build(),
        }
    }

    fn handle<T: DeserializeOwned>(res: Result<ureq::Response, ureq::Error>) -> Result<T> {
        let resp = match res {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) => {
                let body: Option<Envelope<Value>> = r.into_json().ok();
                let msg = body
                    .map(|b| {
                        b.errors
                            .iter()
                            .map(|e| format!("[{}] {}", e.code, e.message))
                            .collect::<Vec<_>>()
                            .join("; ")
                    })
                    .unwrap_or_default();
                return Err(anyhow!("HTTP {code}: {msg}"));
            }
            Err(e) => return Err(anyhow!("网络错误: {e}")),
        };
        let env: Envelope<T> = resp.into_json()?;
        if !env.success {
            return Err(anyhow!("API 错误: {:?}", env.errors));
        }
        env.result.ok_or_else(|| anyhow!("API 返回空结果"))
    }

    fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T> {
        let mut req = self
            .agent
            .get(&format!("{BASE}{path}"))
            .set("Authorization", &format!("Bearer {}", self.token));
        for (k, v) in query {
            req = req.query(k, v);
        }
        Self::handle(req.call())
    }

    fn send<T: DeserializeOwned>(&self, method: &str, path: &str, body: Option<Value>) -> Result<T> {
        let req = self
            .agent
            .request(method, &format!("{BASE}{path}"))
            .set("Authorization", &format!("Bearer {}", self.token));
        Self::handle(match body {
            Some(b) => req.send_json(b),
            None => req.call(),
        })
    }

    /// 校验令牌是否有效
    pub fn verify(&self) -> Result<String> {
        let v: Value = self.get("/user/tokens/verify", &[])?;
        Ok(v["status"].as_str().unwrap_or("unknown").to_string())
    }

    pub fn accounts(&self) -> Result<Vec<Account>> {
        self.get("/accounts", &[("per_page", "50")])
    }

    /// 账户下的所有域名（zone），需要 区域:读取 权限
    pub fn zones(&self, account: &str) -> Result<Vec<Zone>> {
        let mut q = vec![("per_page", "50")];
        if !account.is_empty() {
            q.push(("account.id", account));
        }
        let mut zones: Vec<Zone> = self.get("/zones", &q)?;
        zones.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(zones)
    }

    pub fn tunnels(&self, account: &str) -> Result<Vec<Tunnel>> {
        self.get(
            &format!("/accounts/{account}/cfd_tunnel"),
            &[("is_deleted", "false"), ("per_page", "100")],
        )
    }

    /// 获取隧道的运行令牌（用于 cloudflared service install）
    pub fn tunnel_token(&self, account: &str, tunnel: &str) -> Result<String> {
        self.get(&format!("/accounts/{account}/cfd_tunnel/{tunnel}/token"), &[])
    }

    /// 新建一个由 Cloudflare 面板管理配置的隧道
    pub fn create_tunnel(&self, account: &str, name: &str) -> Result<Tunnel> {
        self.send(
            "POST",
            &format!("/accounts/{account}/cfd_tunnel"),
            Some(json!({ "name": name, "config_src": "cloudflare" })),
        )
    }

    pub fn tunnel_config(&self, account: &str, tunnel: &str) -> Result<TunnelConfig> {
        let v: Value = self.get(
            &format!("/accounts/{account}/cfd_tunnel/{tunnel}/configurations"),
            &[],
        )?;
        let raw = v.get("config").cloned().unwrap_or_else(|| json!({}));
        let raw = if raw.is_null() { json!({}) } else { raw };
        let ingress: Vec<IngressRule> = raw
            .get("ingress")
            .cloned()
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or_default();
        Ok(TunnelConfig {
            version: v["version"].as_i64().unwrap_or(0),
            source: v["source"].as_str().unwrap_or("").to_string(),
            raw,
            ingress,
        })
    }

    /// 保存路由：`routes` 为普通规则，会自动在末尾补上原有兜底规则（没有则 http_status:404）。
    pub fn save_routes(
        &self,
        account: &str,
        tunnel: &str,
        base: &TunnelConfig,
        routes: &[IngressRule],
    ) -> Result<()> {
        for r in routes {
            if r.service.trim().is_empty() {
                return Err(anyhow!("规则的 service 不能为空"));
            }
            if r.hostname.as_deref().unwrap_or("").is_empty() {
                return Err(anyhow!("除兜底规则外，每条规则都必须有 hostname"));
            }
        }
        let catch_all = base
            .ingress
            .last()
            .filter(|r| r.hostname.is_none() && r.path.is_none())
            .cloned()
            .unwrap_or(IngressRule {
                service: "http_status:404".into(),
                ..Default::default()
            });
        let mut ingress: Vec<IngressRule> = routes.to_vec();
        ingress.push(catch_all);

        let mut config = base.raw.clone();
        if !config.is_object() {
            config = json!({});
        }
        config["ingress"] = serde_json::to_value(&ingress)?;
        let _: Value = self.send(
            "PUT",
            &format!("/accounts/{account}/cfd_tunnel/{tunnel}/configurations"),
            Some(json!({ "config": config })),
        )?;
        Ok(())
    }

    /// 根据主机名逐级向上查找所属 zone（a.b.example.com → b.example.com → example.com）
    fn find_zone(&self, hostname: &str) -> Result<Zone> {
        let labels: Vec<&str> = hostname.trim_end_matches('.').split('.').collect();
        for i in 0..labels.len().saturating_sub(1) {
            let candidate = labels[i..].join(".");
            let zones: Vec<Zone> = self.get("/zones", &[("name", candidate.as_str())])?;
            if let Some(z) = zones.into_iter().find(|z| z.name == candidate) {
                return Ok(z);
            }
        }
        Err(anyhow!("找不到 {hostname} 所属的 zone（令牌需要 区域:读取 权限）"))
    }

    /// 创建或更新指向隧道的 CNAME（已代理）
    pub fn upsert_tunnel_cname(&self, hostname: &str, tunnel_id: &str) -> Result<String> {
        let zone = self.find_zone(hostname)?;
        let target = tunnel_cname_target(tunnel_id);
        let existing: Vec<DnsRecord> = self.get(
            &format!("/zones/{}/dns_records", zone.id),
            &[("name", hostname)],
        )?;
        let body = json!({
            "type": "CNAME",
            "name": hostname,
            "content": target,
            "proxied": true,
            "comment": "managed by cf-tunnel-manager",
        });
        if let Some(rec) = existing.iter().find(|r| r.rtype == "CNAME") {
            if rec.content == target {
                return Ok(format!("DNS 已存在: {hostname} → {target}"));
            }
            let _: Value = self.send(
                "PUT",
                &format!("/zones/{}/dns_records/{}", zone.id, rec.id),
                Some(body),
            )?;
            return Ok(format!("DNS 已更新: {hostname} → {target}"));
        }
        if let Some(rec) = existing.first() {
            return Err(anyhow!(
                "{hostname} 已有 {} 记录，请先在 Cloudflare 面板中删除",
                rec.rtype
            ));
        }
        let _: Value = self.send("POST", &format!("/zones/{}/dns_records", zone.id), Some(body))?;
        Ok(format!("DNS 已创建: {hostname} → {target}"))
    }

    /// 删除指向该隧道的 CNAME（只删除确实指向此隧道的记录）
    pub fn delete_tunnel_cname(&self, hostname: &str, tunnel_id: &str) -> Result<String> {
        let zone = self.find_zone(hostname)?;
        let target = tunnel_cname_target(tunnel_id);
        let existing: Vec<DnsRecord> = self.get(
            &format!("/zones/{}/dns_records", zone.id),
            &[("name", hostname), ("type", "CNAME")],
        )?;
        match existing.into_iter().find(|r| r.content == target) {
            Some(rec) => {
                let _: Value = self.send(
                    "DELETE",
                    &format!("/zones/{}/dns_records/{}", zone.id, rec.id),
                    None,
                )?;
                Ok(format!("DNS 已删除: {hostname}"))
            }
            None => Ok(format!("{hostname} 没有指向此隧道的 CNAME，跳过")),
        }
    }
}
