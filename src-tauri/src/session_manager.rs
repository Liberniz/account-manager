use crate::platform::{self, current_platform_name};
use crate::providers::{
  all_provider_infos, classify_top_level_url, get_provider, is_verified_callback_origin,
  NavigationDecision, ProviderId, ProviderInfo,
};
use crate::storage::{
  detect_conflicts, load_or_migrate_store, normalize_uuid, now_ms, save_store_atomic, AccountKey,
  AccountRecord, AccountsStoreFile, AuthState, ConflictItem, QuotaDetail,
};
#[cfg(target_os = "macos")]
use crate::storage::normalize_proxy_url;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::Mutex;
use url::Url;
use uuid::Uuid;

pub const APP_TITLE: &str = "叠号";
#[cfg(desktop)]
const LEFT_PANE_WIDTH: f64 = 312.0; // 账号列宽度（v0.3.0 删除左侧栏后 = 中列 312，勿再加 rail 的 68）
#[cfg(desktop)]
const DEFAULT_WARM_DESKTOP_VIEWS: usize = 6;
/// 暖视图闲置回收时限：非前台视图闲置超过此时长自动关闭（只关视图不删数据，
/// 下次打开冷加载）。专治 SPA 长时间挂着的内存膨胀；工作中 / 待审批的不回收。
#[cfg(desktop)]
const WARM_VIEW_TTL_MS: u64 = 30 * 60 * 1000;
/// TTL 回收后的预热冷却：刚被回收的账号一段时间内不被自动预热，避免关了又开。
#[cfg(desktop)]
const WARM_TTL_EVICT_COOLDOWN_MS: u64 = 60 * 60 * 1000;
/// 隐藏（暖 / 探测）视图的创建尺寸上限：按小尺寸建、切到前台再放大到完整右栏，
/// 减少离屏渲染的合成开销。宽度保留桌面布局量级，避免触发站点窄屏布局影响探针。
#[cfg(desktop)]
const HIDDEN_VIEW_MAX_WIDTH: f64 = 1100.0;
#[cfg(desktop)]
const HIDDEN_VIEW_MAX_HEIGHT: f64 = 720.0;

/// GLaDOS 系站点域名（会话按域名隔离）。
const GLADOS_DOMAINS: &[&str] = &[
  "glados.cloud",
  "glados.one",
  "glados.rocks",
  "glados-facility.com",
  "railgun.info",
];
/// GLaDOS 接口/视图统一 UA（macOS Safari，与账号视图一致，避免平台不一致）。
const GLADOS_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15";

/// 生成 GLaDOS 视图的初始化脚本：在页面脚本运行前，把整行 Cookie 逐项种入
/// 该账号域名（gld:sess 等是 HttpOnly，读不回也无需读，种下后请求自带）。
/// reload=true 时种完立即刷新（更新 Cookie 后让已有视图换上新会话）。
fn glados_cookie_script_impl(cookie: &str, domain: &str, reload: bool) -> String {
  let cookie = cookie.trim();
  let domain = domain.trim().to_lowercase();
  if cookie.is_empty() || domain.is_empty() {
    return "void 0;".to_string();
  }
  let esc_cookie = cookie
    .replace('\\', "\\\\")
    .replace('\'', "\\'")
    .replace('\n', "")
    .replace('\r', "");
  let esc_domain = domain.replace('\\', "\\\\").replace('\'', "\\'");
  let reload_line = if reload {
    "      location.reload();\n"
  } else {
    ""
  };
  format!(
    r#"(() => {{
  try {{
    const host = (location.hostname || '').toLowerCase();
    const domain = '{esc_domain}';
    if (host !== domain && !host.endsWith('.' + domain)) return;
    const raw = '{esc_cookie}';
    for (const pair of raw.split(';')) {{
      const i = pair.indexOf('=');
      if (i <= 0) continue;
      const name = pair.slice(0, i).trim();
      const value = pair.slice(i + 1).trim();
      if (!name) continue;
      document.cookie = name + '=' + value + '; path=/; max-age=2592000; SameSite=Lax';
    }}
{reload_line}  }} catch (_) {{}}
}})();"#
  )
}

fn glados_cookie_script(cookie: &str, domain: &str) -> String {
  glados_cookie_script_impl(cookie, domain, false)
}

/// 解析导入的 Cookie 文本，返回 (name, value, domain) 列表。
/// 支持三种格式：JSON 数组（浏览器扩展导出）、Netscape cookies.txt、
/// HTTP Cookie 请求头（无域名信息，归到服务主域名）。按服务允许域名过滤。
fn parse_imported_cookies(
  raw: &str,
  allowed_hosts: &[String],
  primary_host: &str,
) -> Vec<(String, String, String)> {
  let raw = raw.trim();
  let mut out: Vec<(String, String, String)> = Vec::new();
  if raw.is_empty() {
    return out;
  }
  let domain_ok = |domain: &str| -> bool {
    let d = domain.trim().trim_start_matches('.').to_ascii_lowercase();
    if d.is_empty() {
      return false;
    }
    allowed_hosts
      .iter()
      .any(|h| crate::providers::host_matches(&d, h) || crate::providers::host_matches(h, &d))
  };
  if raw.starts_with('[') || raw.starts_with('{') {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) {
      let items: Vec<&serde_json::Value> = match &v {
        serde_json::Value::Array(a) => a.iter().collect(),
        serde_json::Value::Object(o) => o
          .get("cookies")
          .and_then(|c| c.as_array())
          .map(|a| a.iter().collect())
          .unwrap_or_default(),
        _ => Vec::new(),
      };
      for item in items {
        let name = item.get("name").and_then(|x| x.as_str()).unwrap_or("");
        let value = item.get("value").and_then(|x| x.as_str()).unwrap_or("");
        let domain = item.get("domain").and_then(|x| x.as_str()).unwrap_or("");
        if !name.is_empty() && domain_ok(domain) {
          out.push((
            name.to_string(),
            value.to_string(),
            domain.trim().trim_start_matches('.').to_ascii_lowercase(),
          ));
        }
      }
      return out;
    }
  }
  let netscape_lines = raw
    .lines()
    .filter(|l| l.matches('\t').count() >= 6)
    .count();
  if netscape_lines > 0 {
    for line in raw.lines() {
      let line = line.trim_end();
      if line.is_empty() {
        continue;
      }
      let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
      if line.starts_with('#') {
        continue;
      }
      let parts: Vec<&str> = line.split('\t').collect();
      if parts.len() >= 7 {
        let (domain, name, value) = (parts[0], parts[5], parts[6]);
        if !name.is_empty() && domain_ok(domain) {
          out.push((
            name.to_string(),
            value.to_string(),
            domain.trim().trim_start_matches('.').to_ascii_lowercase(),
          ));
        }
      }
    }
    return out;
  }
  // Cookie 请求头格式：name=value; name2=value2（归主域名）
  for pair in raw.split(';') {
    let pair = pair.trim();
    if let Some(eq) = pair.find('=') {
      let (name, value) = (&pair[..eq], &pair[eq + 1..]);
      let name = name.trim();
      if !name.is_empty() && !name.contains(char::is_whitespace) {
        out.push((
          name.to_string(),
          value.trim().to_string(),
          primary_host.to_string(),
        ));
      }
    }
  }
  out
}

/// 生成导入 Cookie 的初始化脚本：页面加载前按当前主机匹配域名逐个种下。
fn import_cookie_script(raw: &str, allowed_hosts: &[String], primary_host: &str) -> String {
  let cookies = parse_imported_cookies(raw, allowed_hosts, primary_host);
  if cookies.is_empty() {
    return "void 0;".to_string();
  }
  let items: Vec<String> = cookies
    .iter()
    .map(|(n, v, d)| {
      let esc = |x: &str| {
        x.replace('\\', "\\\\")
          .replace('\'', "\\'")
          .replace('\n', "")
          .replace('\r', "")
      };
      format!(
        "{{ n: '{}', v: '{}', d: '{}' }}",
        esc(n),
        esc(v),
        esc(d)
      )
    })
    .collect();
  format!(
    r#"(() => {{
  try {{
    const host = (location.hostname || '').toLowerCase();
    const items = [{}];
    for (const c of items) {{
      if (host === c.d || host.endsWith('.' + c.d)) {{
        try {{
          document.cookie = c.n + '=' + c.v + '; domain=.' + c.d + '; path=/; Secure; SameSite=None';
        }} catch (e) {{}}
      }}
    }}
  }} catch (e) {{}}
}})();"#,
    items.join(", ")
  )
}

/// 更新 Cookie 时在已有视图里执行：种入新 Cookie 并立即刷新。
fn glados_cookie_reset_script(cookie: &str, domain: &str) -> String {
  glados_cookie_script_impl(cookie, domain, true)
}

/// Cookie 是否成对完整（gld 系或 koa 系任一对齐全）。
fn glados_cookie_complete(cookie: &str) -> bool {
  let has_gld = cookie.contains("gld:sess=") && cookie.contains("gld:sess.sig=");
  let has_koa = cookie.contains("koa:sess=") && cookie.contains("koa:sess.sig=");
  has_gld || has_koa
}

/// 归一化用户输入的站点域名（允许粘贴带 https:// 的地址）。
fn normalize_glados_domain(raw: &str) -> Option<String> {
  let mut d = raw.trim().to_lowercase();
  if let Some(rest) = d.strip_prefix("https://") {
    d = rest.to_string();
  } else if let Some(rest) = d.strip_prefix("http://") {
    d = rest.to_string();
  }
  let d = d.split('/').next().unwrap_or("").trim().to_string();
  if GLADOS_DOMAINS.contains(&d.as_str()) {
    Some(d)
  } else {
    None
  }
}

/// 账号实际入口：GLaDOS 会话按域名隔离，用账号自己的域名进控制台；
/// 其余服务用 provider 规格里的入口。
fn entry_url_for(account: &AccountRecord) -> Url {
  if account.provider_id == ProviderId::glados() && !account.gd_domain.is_empty() {
    if let Ok(u) = Url::parse(&format!("https://{}/console", account.gd_domain)) {
      return u;
    }
  }
  Url::parse(&get_provider(&account.provider_id).info.entry_url).expect("valid provider entry url")
}

struct GladosStatus {
  email: String,
  left_days: f64,
  points: Option<u64>,
  streak: Option<u64>,
}

enum GladosFetch {
  Ok(GladosStatus),
  Invalid,
  Failed(String),
}

// 桌面与移动端共用：身份输入捕获 + 额度抓取器（__maamRefreshBackendQuota）都在这段里，
// 移动端早期漏注入它，导致手机上额度永远抓不到（v0.11.7 修）。
const LOGIN_CAPTURE_INIT_JS: &str = r#"(() => {
  try {
    if (location.protocol !== 'https:') return;
    if (window !== window.top) return;
    const initHost = (location.hostname || '').toLowerCase();
    const isPrimaryHost = initHost === 'muse.ai' || initHost.endsWith('.muse.ai');
    const origFetch = window.fetch;
    const setQuota = (text, pct) => {
      if (!text) return;
      const cleanPct = typeof pct === 'number' && Number.isFinite(pct)
        ? Math.max(0, Math.min(100, Math.round(pct)))
        : null;
      const obj = { text: String(text).slice(0, 48), pct: cleanPct };
      window.__maamQuota = obj;
      try { localStorage.setItem('__maam_cached_quota__', JSON.stringify(obj)); } catch (_) {}
    };
    const saveDetail = (detail) => {
      if (!detail || !detail.planLabel) return;
      window.__maamQuotaDetail = detail;
      try { localStorage.setItem('__maam_cached_quota_detail_v2__', JSON.stringify(detail)); } catch (_) {}
      const rem = typeof detail.planUsedPercent === 'number'
        ? Math.max(0, Math.min(100, 100 - detail.planUsedPercent))
        : null;
      setQuota(detail.planValue || detail.planLabel, rem);
    };
    const mapSub = (node) => {
      if (!node || typeof node !== 'object') return null;
      const s = (node.subscription && typeof node.subscription === 'object' && node.subscription.usage)
        ? node.subscription
        : node;
      const u = s.usage;
      if (!u || typeof u !== 'object') return null;
      if (!('state' in u) && !('percentUsed' in u) && !('percent_used' in u) && !('quotaStatus' in u) && !('quota_status' in u)) {
        return null;
      }
      const subType = s.subscriptionType || s.subscription_type || '';
      const tierName = (s.tier && typeof s.tier.name === 'string' && s.tier.name.trim()) || '';
      const planLabel = (typeof s.usageRowLabel === 'string' && s.usageRowLabel.trim())
        || (typeof s.usage_row_label === 'string' && s.usage_row_label.trim())
        || tierName
        || (subType === 'PAID' ? '订阅版' : subType === 'COMPLIMENTARY' ? '赠送版' : subType === 'FREE' ? '免费版' : '基础额度');
      const rawPct = typeof u.percentUsed === 'number' ? u.percentUsed : u.percent_used;
      const qStatus = u.quotaStatus || u.quota_status || '';
      let planUsedPercent = null;
      if (u.state !== 'UNLIMITED' && typeof rawPct === 'number' && Number.isFinite(rawPct)) {
        planUsedPercent = Math.max(0, Math.min(100, Math.round(rawPct)));
      } else if (qStatus === 'DEPLETED') {
        planUsedPercent = 100;
      }
      const rawVal = (typeof s.usageRowValueLabel === 'string' && s.usageRowValueLabel.trim())
        || (typeof s.usage_row_value_label === 'string' && s.usage_row_value_label.trim())
        || '';
      const planValue = rawVal
        || (u.state === 'UNLIMITED' ? '无限额度'
          : planUsedPercent !== null ? ('已使用 ' + planUsedPercent + '%')
          : qStatus === 'DEPLETED' ? '已用尽'
          : qStatus === 'LOW' ? '额度偏低'
          : '额度充足');
      let planSubtext = (typeof s.statusSubtitle === 'string' && s.statusSubtitle.trim())
        || (typeof s.status_subtitle === 'string' && s.status_subtitle.trim())
        || (typeof s.usageRowFooter === 'string' && s.usageRowFooter.trim())
        || (typeof s.usage_row_footer === 'string' && s.usage_row_footer.trim())
        || null;
      if (!planSubtext) {
        const rawReset = u.resetsAt ?? u.resets_at;
        if (typeof rawReset === 'number' && rawReset > 1000000000) {
          const ms = rawReset > 100000000000 ? rawReset : rawReset * 1000;
          const d = new Date(ms);
          if (!Number.isNaN(d.getTime())) {
            planSubtext = '将在 ' + (d.getMonth() + 1) + '月' + d.getDate() + '日重置';
          }
        }
      }
      const topupVal = (typeof s.topupRowValueLabel === 'string' && s.topupRowValueLabel.trim())
        || (typeof s.topup_row_value_label === 'string' && s.topup_row_value_label.trim())
        || '';
      const topupBal = typeof s.topupBalance === 'number' ? s.topupBalance : s.topup_balance;
      const topupTot = typeof s.topupTotal === 'number' ? s.topupTotal : s.topup_total;
      let extraLabel = null;
      let extraValue = null;
      let extraSubtext = null;
      let extraUsedPercent = null;
      if (topupVal || (typeof topupTot === 'number' && topupTot > 0)) {
        extraLabel = (typeof s.topupRowLabel === 'string' && s.topupRowLabel.trim())
          || (typeof s.topup_row_label === 'string' && s.topup_row_label.trim())
          || '额外的使用额度';
        if (typeof topupTot === 'number' && topupTot > 0 && typeof topupBal === 'number') {
          extraUsedPercent = Math.max(0, Math.min(100, Math.round(((topupTot - topupBal) / topupTot) * 100)));
        }
        extraValue = topupVal || (extraUsedPercent !== null ? ('已使用 ' + extraUsedPercent + '%') : null);
        extraSubtext = '从不过期';
      }
      return {
        planLabel,
        planValue,
        planSubtext,
        planUsedPercent,
        extraLabel,
        extraValue,
        extraSubtext,
        extraUsedPercent
      };
    };
    window.__maamMapSub = mapSub;
    window.__maamSaveDetail = saveDetail;

    const scanTpChunk = (chunk) => {
      if (!Array.isArray(chunk)) return;
      for (let i = 0; i < chunk.length; i++) {
        const item = chunk[i];
        if (Array.isArray(item)) {
          scanTpChunk(item);
          continue;
        }
        if (typeof item === 'function') {
          let src = '';
          try { src = Function.prototype.toString.call(item); } catch (_) { continue; }
          if (src.includes('fetchSubscriptionAction')) {
            const mAct = src.match(/createServerReference\)\("([0-9a-f]{32,64})"[^)]*"fetchSubscriptionAction"\)/);
            if (mAct) window.__maamSubActionId = mAct[1];
            if (i > 0 && typeof chunk[i - 1] === 'number') {
              window.__maamSubModId = chunk[i - 1];
            }
          }
          if (src.includes('preloadHatchSettingsData')) {
            const mPre = src.match(/\.A\((\d+)\)\.then\(\(\{preloadHatchSettingsData\b/);
            if (mPre) window.__maamPreloadModId = parseInt(mPre[1], 10);
          }
        }
      }
    };

    if ((location.hostname || '').endsWith('muse.ai')) {
      try {
        const tpArr = Array.isArray(globalThis.TURBOPACK) ? globalThis.TURBOPACK : [];
        tpArr.forEach(scanTpChunk);
        const origArrPush = Array.prototype.push;
        tpArr.push = function(...items) {
          items.forEach(scanTpChunk);
          return origArrPush.apply(this, items);
        };
        let tpRuntime = (!Array.isArray(globalThis.TURBOPACK) && globalThis.TURBOPACK) ? globalThis.TURBOPACK : null;
        if (tpRuntime && typeof tpRuntime.push === 'function') {
          const origObjPush = tpRuntime.push.bind(tpRuntime);
          tpRuntime.push = function(...items) {
            items.forEach(scanTpChunk);
            return origObjPush(...items);
          };
        } else {
          Object.defineProperty(globalThis, 'TURBOPACK', {
            configurable: true,
            enumerable: true,
            get() {
              return tpRuntime || tpArr;
            },
            set(val) {
              if (val && typeof val === 'object' && !Array.isArray(val) && typeof val.push === 'function') {
                const origPush = val.push.bind(val);
                val.push = function(...items) {
                  items.forEach(scanTpChunk);
                  return origPush(...items);
                };
                tpRuntime = val;
              } else {
                tpRuntime = val;
              }
            }
          });
        }
      } catch (_) {}
    }

    window.__maamRefreshBackendQuota = async (force) => {
      if (window.__maamQuotaInflight) return;
      const now = Date.now();
      if (!force && window.__maamQuotaFetchedAt && now - window.__maamQuotaFetchedAt < 90000) return;
      const curHost = (location.hostname || '').toLowerCase();
      const tpGlobal = globalThis.TURBOPACK;
      if (!tpGlobal || Array.isArray(tpGlobal) || typeof tpGlobal.push !== 'function') return;
      window.__maamQuotaInflight = true;
      try {
        if (!window.__maamTp) {
          tpGlobal.push(['__maam_init__', 999999991, (ctx) => { window.__maamTp = ctx; }]);
          tpGlobal.push(['__maam_run__', { otherChunks: [], runtimeModuleIds: [999999991] }]);
        }
        const tp = window.__maamTp;
        if (!tp) return;
        if (!window.__maamSubModId && !window.__maamPreloadModId && !window.__maamScriptsScanned) {
          window.__maamScriptsScanned = true;
          const scripts = Array.from(document.querySelectorAll('script[src*="/_next/static/"]'));
          for (const sc of scripts) {
            if (!sc.src) continue;
            try {
              const txt = await origFetch.call(window, sc.src, { cache: 'force-cache' }).then((r) => r.text());
              const mPre = txt.match(/\.A\((\d+)\)\.then\(\(\{preloadHatchSettingsData\b/);
              if (mPre) window.__maamPreloadModId = parseInt(mPre[1], 10);
              const mAct = txt.match(/createServerReference\)\("([0-9a-f]{32,64})"[^)]*"fetchSubscriptionAction"\)/);
              if (mAct) window.__maamSubActionId = mAct[1];
              if (window.__maamPreloadModId && window.__maamSubActionId) break;
            } catch (_) {}
          }
        }
        if (!window.__maamSubModId && window.__maamPreloadModId && typeof tp.A === 'function') {
          await tp.A(window.__maamPreloadModId).catch(() => {});
        }
        if (window.__maamSubModId && typeof tp.i === 'function') {
          const mod = tp.i(window.__maamSubModId);
          const fn = mod && (mod.f || mod.default || Object.values(mod).find((x) => typeof x === 'function'));
          if (typeof fn === 'function') {
            const res = await fn({ includeAgreement: true });
            const mapped = mapSub(res);
            if (mapped) {
              window.__maamQuotaFetchedAt = Date.now();
              saveDetail(mapped);
              return;
            }
          }
        }
        let callServerFn = null;
        if (tp.c && typeof tp.c.values === 'function') {
          for (const m of tp.c.values()) {
            if (m && m.exports && typeof m.exports.callServer === 'function') {
              callServerFn = m.exports.callServer;
              break;
            }
          }
        }
        const aid = window.__maamSubActionId || '40e0249eeae158685b6a8d0c3b203f53dd4f2c7d63';
        if (callServerFn && aid) {
          const res = await callServerFn(aid, [{ includeAgreement: true }]);
          const mapped = mapSub(res);
          if (mapped) {
            window.__maamQuotaFetchedAt = Date.now();
            saveDetail(mapped);
          }
        }
      } catch (_) {
      } finally {
        window.__maamQuotaInflight = false;
      }
    };

    const inspectNode = (node, depth, skipSub) => {
      if (!node || typeof node !== 'object' || depth > 6) return;
      if (Array.isArray(node)) {
        for (let i = 0; i < node.length && i < 15; i++) inspectNode(node[i], depth + 1, skipSub);
        return;
      }
      if (typeof node.email === 'string' && /^[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}$/.test(node.email.trim())) {
        window.__maamApiEmail = node.email.trim().toLowerCase();
      }
      if (typeof node.avatar_url === 'string' && node.avatar_url.startsWith('http')) {
        window.__maamApiAvatar = node.avatar_url;
      }
      if (typeof node.picture === 'string' && node.picture.startsWith('http')) {
        window.__maamApiAvatar = node.picture;
      }
      let nextSkipSub = Boolean(skipSub);
      if (!nextSkipSub) {
        const mapped = mapSub(node);
        if (mapped) {
          saveDetail(mapped);
          nextSkipSub = true;
        }
      }
      const remCredits = node.remaining_credits ?? node.credits_remaining ?? node.credit_balance ?? node.quota_remaining;
      if (typeof remCredits === 'number' && Number.isFinite(remCredits)) {
        const total = node.total_credits ?? node.monthly_limit ?? node.quota_limit;
        if (typeof total === 'number' && total > 0) {
          const pct = Math.max(0, Math.min(100, Math.round((remCredits / total) * 100)));
          setQuota('剩余 ' + remCredits + '/' + total, pct);
        } else {
          setQuota('剩余额度 ' + remCredits, null);
        }
      }
      if (node.code === 'out_of_credits' || node.error === 'rate_limit_exceeded') {
        setQuota('额度已用尽', 0);
      }
      const keys = Object.keys(node);
      for (let i = 0; i < keys.length && i < 24; i++) {
        const v = node[keys[i]];
        if (v && typeof v === 'object') inspectNode(v, depth + 1, nextSkipSub);
      }
    };
    const inspectText = (txt) => {
      if (typeof txt !== 'string' || txt.length < 2 || txt.length > 600000) return;
      if (!/percent_used|percentUsed|quota_status|quotaStatus|usage_row_value_label|usageRowValueLabel|topup_balance|topupBalance|remaining_credits|credit_balance|out_of_credits|UNLIMITED|email|credits|allowance|balance|usage|tokens|billing|subscription|harkTokens|dailyLimit|dailyUsed|poolLimit|poolUsed|dailyResetsAt|poolResetsAt|meters/i.test(txt)) return;
      try {
        inspectNode(JSON.parse(txt), 0, false);
        return;
      } catch (_) {}
      const lines = txt.split('\n');
      for (let i = 0; i < lines.length && i < 80; i++) {
        const idx = lines[i].indexOf(':');
        if (idx > 0 && idx < 12) {
          const rest = lines[i].slice(idx + 1).trim();
          if (rest.startsWith('{') || rest.startsWith('[')) {
            try { inspectNode(JSON.parse(rest), 0, false); } catch (_) {}
          }
        }
      }
    };
    if (isPrimaryHost) {
      if (typeof origFetch === 'function') {
        window.fetch = function(...args) {
          const reqUrl = typeof args[0] === 'string' ? args[0] : (args[0] && args[0].url) || '';
          const p = origFetch.apply(this, args);
          p.then((res) => {
            try {
              const ct = (res.headers && res.headers.get('content-type')) || '';
              if (ct.includes('json') || ct.includes('text')) {
                res.clone().text().then(inspectText).catch(() => {});
              }
              if (reqUrl.includes('/api/chat') || reqUrl.includes('/api/messages')) {
                clearTimeout(window.__maamPostChatTimer);
                window.__maamPostChatTimer = setTimeout(() => {
                  if (typeof window.__maamRefreshBackendQuota === 'function') {
                    window.__maamRefreshBackendQuota(true);
                  }
                }, 8000);
              }
            } catch (_) {}
          }).catch(() => {});
          return p;
        };
      }
      const OrigWS = window.WebSocket;
      if (typeof OrigWS === 'function') {
        const WrappedWS = function(...args) {
          const ws = new OrigWS(...args);
          ws.addEventListener('message', (ev) => {
            if (typeof ev.data === 'string') inspectText(ev.data);
          });
          return ws;
        };
        WrappedWS.prototype = OrigWS.prototype;
        Object.assign(WrappedWS, OrigWS);
        window.WebSocket = WrappedWS;
      }
    }
    const capture = (el) => {
      if (!el || typeof el.value !== 'string') return;
      const v = el.value.trim();
      if (/^[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}$/.test(v)) {
        window.__maamTypedIdentity = v.toLowerCase();
        try { sessionStorage.setItem('__maam_typed_identity__', window.__maamTypedIdentity); } catch (_) {}
      } else if (/^\+?\d[\d\s-]{6,16}$/.test(v) && (el.type === 'tel' || /手机|phone|tel/i.test(el.placeholder || el.name || ''))) {
        window.__maamTypedPhone = v.replace(/\s+/g, '');
        try { sessionStorage.setItem('__maam_typed_phone__', window.__maamTypedPhone); } catch (_) {}
      }
    };
    document.addEventListener('input', (e) => capture(e.target), true);
    document.addEventListener('change', (e) => capture(e.target), true);
    document.addEventListener('blur', (e) => capture(e.target), true);
    document.addEventListener('submit', () => {
      document.querySelectorAll('input').forEach(capture);
    }, true);
    window.addEventListener('keydown', (e) => {
      if ((e.metaKey || e.ctrlKey) && !e.shiftKey && !e.altKey) {
        const m = e.key && e.key.match(/^[1-9]$/);
        if (m) {
          window.__maamPendingHotkey = parseInt(m[0], 10);
        }
      }
    }, true);
  } catch (_) {}
})();"#;

#[cfg(desktop)]
const DOM_PAINT_READY_JS: &str = r#"(() => {
  try {
    if (location.href === 'about:blank') return false;
    if (document.readyState === 'loading') return false;
    const body = document.body;
    if (!body) return false;
    const host = (location.hostname || '').toLowerCase();
    const isVisibleEl = (el) => {
      if (!el) return false;
      const r = el.getBoundingClientRect();
      if (r.width < 16 || r.height < 16) return false;
      try {
        const st = getComputedStyle(el);
        if (st.display === 'none' || st.visibility === 'hidden' || st.opacity === '0') return false;
      } catch (_) {}
      return true;
    };
    const textLen = (body.innerText || '').trim().length;
    if (textLen >= 4) return true;
    const els = body.querySelectorAll('input, button, svg, img, canvas, textarea, [role="button"]');
    for (let i = 0; i < els.length && i < 40; i++) {
      if (isVisibleEl(els[i])) return true;
    }
    return false;
  } catch (_) {
    return false;
  }
})()"#;

#[cfg(desktop)]
/// 自动审批脚本：找到审批卡的「允许一次/允许」按钮，先爬卡片文本查高危
/// 关键词，命中返回 blocked 不点；有允许+拒绝成对按钮才认为是真审批卡。
/// 群聊驱动脚本：检测输入框 / 填入并发送 / 轮询回复（文本尾部截取法）。
const GROUP_COMPOSER_CHECK_JS: &str = r#"(() => {
  const vis = (el) => !!el && el.offsetParent !== null;
  const tas = Array.from(document.querySelectorAll('textarea')).filter(vis);
  const ces = Array.from(document.querySelectorAll('[contenteditable="true"]')).filter(vis);
  return (tas.length || ces.length) ? 'yes' : 'no';
})()"#;

const GROUP_SEND_JS: &str = r#"(() => {
  try {
    const PROMPT = __PROMPT_JSON__;
    const vis = (el) => !!el && el.offsetParent !== null;
    const candidates = [
      ...document.querySelectorAll('textarea'),
      ...document.querySelectorAll('[contenteditable="true"]')
    ].filter(vis);
    if (!candidates.length) return 'no-composer';
    candidates.sort((a, b) => b.getBoundingClientRect().top - a.getBoundingClientRect().top);
    const box = candidates[0];
    box.focus();
    if (box.tagName === 'TEXTAREA' || box.tagName === 'INPUT') {
      const proto = Object.getPrototypeOf(box);
      const setter = Object.getOwnPropertyDescriptor(proto, 'value');
      if (setter && setter.set) setter.set.call(box, PROMPT); else box.value = PROMPT;
      box.dispatchEvent(new Event('input', { bubbles: true }));
    } else {
      document.execCommand('selectAll', false, undefined);
      const ok = document.execCommand('insertText', false, PROMPT);
      if (!ok || !(box.innerText || '').includes(PROMPT.slice(0, 12))) {
        box.textContent = PROMPT;
        box.dispatchEvent(new InputEvent('input', { bubbles: true }));
      }
    }
    const btns = Array.from(document.querySelectorAll('button')).filter(vis);
    const send = btns.find((b) => /发送|send/i.test((b.getAttribute('aria-label') || '') + ' ' + (b.innerText || '')));
    if (send) { send.click(); return 'sent'; }
    box.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', code: 'Enter', keyCode: 13, bubbles: true }));
    return 'sent';
  } catch (e) {
    return 'error';
  }
})()"#;

const GROUP_POLL_JS: &str = r#"(() => {
  try {
    const HEAD = __HEAD_JSON__;
    const btns = Array.from(document.querySelectorAll('button')).filter((b) => b.offsetParent !== null);
    const working = btns.some((b) => /停止|stop/i.test((b.getAttribute('aria-label') || '') + ' ' + (b.innerText || '')));
    const full = (document.body && document.body.innerText) || '';
    let text = '';
    const idx = full.lastIndexOf(HEAD);
    if (idx >= 0) text = full.slice(idx + HEAD.length).trim();
    if (text.length > 6000) text = text.slice(text.length - 6000);
    return JSON.stringify({ working, text });
  } catch (e) {
    return JSON.stringify({ working: false, text: '' });
  }
})()"#;

const AUTO_APPROVE_JS: &str = r#"(() => {
  try {
    const textOf = (el) => (el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim();
    const btns = Array.from(document.querySelectorAll('button')).filter((b) => b.offsetParent !== null);
    const isAllowOnce = (t) => /^(允许一次|allow once)$/i.test(t);
    const isAllow = (t) => /^(允许|批准|同意|allow|approve)$/i.test(t);
    const isDeny = (t) => /^(拒绝|取消|deny|reject|cancel)$/i.test(t);
    let allow = btns.find((b) => isAllowOnce(textOf(b))) || btns.find((b) => isAllow(textOf(b)));
    if (!allow) return 'none';
    const card = allow.closest('div, section, form, dialog') || allow.parentElement;
    let cardText = card ? textOf(card) : '';
    let node = allow;
    for (let i = 0; i < 5 && node && cardText.length < 40; i++) {
      node = node.parentElement;
      if (node) cardText = textOf(node);
    }
    const siblings = card ? Array.from(card.querySelectorAll('button')) : [];
    const hasDeny = siblings.some((b) => isDeny(textOf(b)));
    if (!hasDeny) return 'none';
    const danger = /(删除|注销|退出登录|退出账号|支付|付款|改密|修改密码|重置密码|delete|remove|sign out|log out|pay now|payment|change password|reset password)/i;
    if (danger.test(cardText)) return 'blocked';
    allow.click();
    return 'clicked';
  } catch (e) {
    return 'none';
  }
})()"#;

const IDENTITY_PROBE_JS: &str = r#"(() => {
  try {
    const pendingHotkey = window.__maamPendingHotkey || null;
    window.__maamPendingHotkey = null;
    document.querySelectorAll('input').forEach((el) => {
      const v = (el.value || '').trim();
      if (/^[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}$/.test(v)) {
        window.__maamTypedIdentity = v.toLowerCase();
        try { sessionStorage.setItem('__maam_typed_identity__', window.__maamTypedIdentity); } catch (_) {}
      }
    });
    let typed = window.__maamTypedIdentity || '';
    let phone = window.__maamTypedPhone || '';
    try {
      typed = typed || sessionStorage.getItem('__maam_typed_identity__') || '';
      phone = phone || sessionStorage.getItem('__maam_typed_phone__') || '';
    } catch (_) {}
    const host = (location.hostname || '').toLowerCase();
    const path = (location.pathname || '').toLowerCase();
    const isPrimary = host === 'muse.ai' || host.endsWith('.muse.ai') || host === 'app.hark.com' || host.endsWith('.hark.com');
    const isExternalLoginHost = host === 'meta.com' || host.endsWith('.meta.com') || host === 'facebook.com' || host.endsWith('.facebook.com') || host === 'appleid.apple.com';
    const makeLoggedOut = () => {
      window.__maamQuota = null;
      window.__maamQuotaDetail = null;
      try {
        localStorage.removeItem('__maam_cached_quota__');
        localStorage.removeItem('__maam_cached_quota_detail_v2__');
      } catch (_) {}
      return JSON.stringify({ auth: false, loggedOut: true, typed: typed || phone, email: '', avatar: '', quotaText: '', quotaPct: null, quotaDetail: null, sessionState: 'unknown', pendingHotkey });
    };
    const makeLoading = () => JSON.stringify({ auth: false, loggedOut: false, typed: typed || phone, email: '', avatar: '', quotaText: '', quotaPct: null, quotaDetail: null, sessionState: 'unknown', pendingHotkey });
    // 会话状态启发式检测（仅 muse.ai）：waiting=页面上有审批请求，
    // working=正在生成（有停止按钮），active=有可用的会话输入框，idle=其他。
    const detectPageError = () => {
      try {
        const title = (document.title || '').toLowerCase();
        const text = ((document.body && document.body.innerText) || '').slice(0, 3000);
        const lower = text.toLowerCase();
        const strong = ['account has been disabled', 'account suspended', '账号已被停用', '账号已被封禁', '账号被限制'];
        if (strong.some((k) => lower.includes(k) || title.includes(k))) return true;
        const weak = ['something went wrong', '页面出错了', '页面加载失败', '无法访问此网站', 'bad gateway', 'service unavailable', 'access denied'];
        const shortPage = text.trim().length < 2500;
        if (shortPage && weak.some((k) => lower.includes(k) || title.includes(k))) return true;
        return false;
      } catch (_) {
        return false;
      }
    };
    const detectSessionState = () => {
      window.__maamPendingDetail = '';
      try {
        if (!(host === 'muse.ai' || host.endsWith('.muse.ai'))) return 'unknown';
        const vis = (el) => {
          if (!el) return false;
          const r = el.getBoundingClientRect();
          if (r.width < 2 || r.height < 2) return false;
          const st = window.getComputedStyle(el);
          return st.display !== 'none' && st.visibility !== 'hidden';
        };
        const btnText = (el) => (((el.innerText || el.textContent || '') + ' ' + (el.getAttribute('aria-label') || '')).trim());
        const buttons = Array.from(document.querySelectorAll('button, [role="button"]')).filter(vis);
        // 待审批检测（v0.3.2 收紧）：只认审批专用词，且允许/拒绝按钮必须同处一个
        // 小容器（祖先 5 层内）才算一张审批卡。旧版用宽词表（确认/取消等通用词）
        // 做全页散布匹配，任意对话框的确认+取消按钮对都会误报待审批；
        // 正文关键词路径也一并去掉（聊天内容本身什么都可能写）。
        const allowRe = /允许|批准|同意|allow|approve/i;
        const denyRe = /拒绝|deny|reject/i;
        const allowBtns = buttons.filter((b) => { const t = btnText(b); return allowRe.test(t) && !denyRe.test(t); });
        const denyBtns = buttons.filter((b) => denyRe.test(btnText(b)));
        const shareContainer = (a, b) => {
          let n = a.parentElement;
          for (let i = 0; i < 5 && n; i++) { if (n.contains(b)) return true; n = n.parentElement; }
          return false;
        };
        let isWaiting = false;
        let cardBtn = null;
        for (const a of allowBtns) { for (const d of denyBtns) { if (shareContainer(a, d)) { isWaiting = true; cardBtn = a; break; } } if (isWaiting) break; }
        if (isWaiting) {
          try {
            let n = cardBtn;
            for (let i = 0; i < 4 && n && n.parentElement; i++) n = n.parentElement;
            const t = ((n && n.innerText) || '').replace(/\s+/g, ' ').trim();
            window.__maamPendingDetail = t.slice(0, 160);
          } catch (_) {}
          return 'waiting';
        }
        // 工作中检测（v0.4.0 收紧）：旧版拿 /停止|stop/ 对按钮做子串匹配，
        // 又拿「正在思考|正在生成」扫整页正文——聊天历史里出现过这些词
        // （尤其生成形象的会话）状态就永久粘在「工作中」。改为：停止按钮
        // 只认等值文案；进行时文案只认独立的小状态元素（短文本、少子
        // 节点、可见），不扫聊天正文。
        const stopRe = /^(停止|停止生成|停止回答|stop|stop generating|stop responding)[\s.…·]*$/i;
        const hasStop = buttons.some((b) => stopRe.test(btnText(b).trim()));
        if (hasStop) return 'working';
        const statusRe = /正在思考|正在生成|正在回复|thinking|generating|responding/i;
        const hasStatus = Array.from(document.querySelectorAll('div, span, p')).filter(vis).some((el) => {
          const t = (el.innerText || '').trim();
          return t.length > 0 && t.length <= 24 && el.querySelectorAll('*').length <= 2 && statusRe.test(t);
        });
        if (hasStatus) return 'working';
        const hasComposer = Array.from(document.querySelectorAll('textarea, [contenteditable="true"]')).some(vis);
        if (hasComposer) return 'active';
        return 'idle';
      } catch (_) {
        return 'unknown';
      }
    };
    if (document.readyState !== 'complete') {
      return makeLoading();
    }
    const loginInputs = document.querySelectorAll('input[type="email"], input[type="password"], input[autocomplete="one-time-code"], input[placeholder*="邮箱"], input[placeholder*="手机"], input[placeholder*="email" i], input[placeholder*="phone" i]');
    const hasVisibleLoginInput = () => {
      for (const inp of loginInputs) {
        if (inp.disabled || inp.readOnly) continue;
        const r = inp.getBoundingClientRect();
        if (r.width > 20 && r.height > 15) return true;
      }
      return false;
    };
    const hasChatComposer = Array.from(document.querySelectorAll('textarea, [contenteditable="true"]')).some((el) => {
      if (el.disabled || el.readOnly) return false;
      const r = el.getBoundingClientRect();
      return r.width > 120 && r.height > 20;
    });
    if (host === 'glados.cloud' || host === 'glados.one' || host === 'glados.rocks' || host === 'glados-facility.com' || host === 'railgun.info') {
      if (path.includes('/login')) {
        return makeLoggedOut();
      }
      if (path.startsWith('/console')) {
        return JSON.stringify({ auth: true, loggedOut: false, typed: '', email: '', avatar: '', quotaText: '', quotaPct: null, quotaDetail: null, sessionState: 'unknown', pendingHotkey });
      }
      return makeLoading();
    }
    if (isExternalLoginHost) {
      if (/^\/(login|signin|signup|auth)\b/.test(path) || hasVisibleLoginInput()) {
        return makeLoggedOut();
      }
      return makeLoading();
    }
    if (!isPrimary) {
      return makeLoading();
    }
    if (/^\/(login|signin|signup|auth)\b/.test(path)) {
      return makeLoggedOut();
    }
    if (!hasChatComposer && !/^\/(settings|profile|account)\b/.test(path) && hasVisibleLoginInput()) {
      return makeLoggedOut();
    }
    const bodyText = (document.body && document.body.innerText) || '';
    if (!hasChatComposer && /登录或创建账户|Log in or sign up|Sign in to|登录以继续|通过 Google 继续|Continue with Google|通过 Apple 继续|Continue with Apple/i.test(bodyText)) {
      return makeLoggedOut();
    }

    const extractAvatar = () => {
      const selectors = [
        '[data-hatch-media-owner="avatar-layer"]',
        '[data-hatch-avatar-host]:not([data-hatch-avatar-host-hidden="true"]) img',
        '[data-hatch-avatar-host]:not([data-hatch-avatar-host-hidden="true"]) video',
        '[data-hatch-avatar-host] img',
        '[data-hatch-avatar-host] video',
        '[data-hatch-avatar-media-static] img',
        '[data-hatch-avatar-media-static] video',
        '[class*="hatch-avatar"] img',
        '[class*="hatch-avatar"] video',
        '[data-avatar-parity-side] img',
        '[data-testid*="avatar" i] img',
        '[data-testid*="user" i] img',
        'header [class*="avatar" i] img',
        'nav [class*="avatar" i] img',
        'button[aria-label*="Profile" i] img',
        'button[aria-label*="Account" i] img',
        'button[aria-label*="User" i] img',
        'button[aria-label*="Settings" i] img',
        'img[src^="blob:"]',
        '[class*="avatar" i] img',
        'img[alt*="avatar" i]',
        'img[src*="avatar" i]'
      ];
      let target = null;
      for (const sel of selectors) {
        const isHatchAvatar = sel.includes('hatch');
        const list = document.querySelectorAll(sel);
        for (const el of list) {
          if (el.closest && el.closest('.landing-rebus-avatar-slot')) continue;
          const r = el.getBoundingClientRect();
          if (!isHatchAvatar && (r.width < 16 || r.height < 16 || r.width > 520 || Math.abs(r.width - r.height) > 64)) continue;
          if (isHatchAvatar && r.width > 520) continue;
          if (el.tagName === 'IMG' && el.complete && el.naturalWidth > 0) {
            target = el;
            break;
          }
          if (el.tagName === 'VIDEO' && el.readyState >= 2 && el.videoWidth > 0) {
            target = el;
            break;
          }
        }
        if (target) break;
      }
      if (!target) return window.__maamApiAvatar || window.__maamAvatarData || '';
      const srcKey = target.currentSrc || target.src || target.poster || '';
      if (srcKey && window.__maamAvatarKey === srcKey && window.__maamAvatarData) {
        return window.__maamAvatarData;
      }
      try {
        const sw = target.tagName === 'VIDEO' ? target.videoWidth : target.naturalWidth;
        const sh = target.tagName === 'VIDEO' ? target.videoHeight : target.naturalHeight;
        if (!sw || !sh) return window.__maamApiAvatar || window.__maamAvatarData || '';
        const size = 72;
        const canvas = document.createElement('canvas');
        canvas.width = size;
        canvas.height = size;
        const ctx = canvas.getContext('2d');
        if (!ctx) return '';
        const side = Math.min(sw, sh);
        const sx = (sw - side) / 2;
        const sy = (sh - side) / 2;
        ctx.drawImage(target, sx, sy, side, side, 0, 0, size, size);
        const px = ctx.getImageData(0, 0, size, size).data;
        let visible = 0;
        for (let i = 3; i < px.length; i += 64) {
          if (px[i] > 12) { visible++; if (visible >= 4) break; }
        }
        if (visible < 4) return window.__maamApiAvatar || window.__maamAvatarData || '';
        let dataUrl = canvas.toDataURL('image/webp', 0.86);
        if (!dataUrl || dataUrl.length < 32) {
          dataUrl = canvas.toDataURL('image/png');
        }
        if (dataUrl && dataUrl.startsWith('data:image/') && dataUrl.length < 60000) {
          window.__maamAvatarKey = srcKey;
          window.__maamAvatarData = dataUrl;
          return dataUrl;
        }
      } catch (_) {}
      return window.__maamApiAvatar || window.__maamAvatarData || '';
    };

    const extractQuota = () => {
      if (isPrimary) {
        if (typeof window.__maamRefreshBackendQuota === 'function') {
          window.__maamRefreshBackendQuota(false);
        }
      }

      if (window.__maamQuotaDetail && window.__maamQuotaDetail.planLabel) {
        const d = window.__maamQuotaDetail;
        const rem = typeof d.planUsedPercent === 'number' ? Math.max(0, 100 - d.planUsedPercent) : null;
        return { text: d.planValue || d.planLabel, pct: rem, detail: d };
      }

      try {
        const cachedV2 = localStorage.getItem('__maam_cached_quota_detail_v2__');
        if (cachedV2) {
          const d = JSON.parse(cachedV2);
          if (d && d.planLabel) {
            window.__maamQuotaDetail = d;
            const rem = typeof d.planUsedPercent === 'number' ? Math.max(0, 100 - d.planUsedPercent) : null;
            return { text: d.planValue || d.planLabel, pct: rem, detail: d };
          }
        }
      } catch (_) {}

      if (host.endsWith('hark.com')) {
        const mDaily = bodyText.match(/(?:已使用每日上限的\s*(\d+(?:\.\d+)?)\s*%|(\d+(?:\.\d+)?)\s*%\s*of\s*daily\s*limit\s*used)/i);
        const mMonthly = bodyText.match(/(?:已使用每月上限的\s*(\d+(?:\.\d+)?)\s*%|(\d+(?:\.\d+)?)\s*%\s*of\s*monthly\s*limit\s*used)/i);
        if (mDaily || mMonthly) {
          const dPct = mDaily ? Math.max(0, Math.min(100, Math.round(parseFloat(mDaily[1] || mDaily[2])))) : null;
          const mPct = mMonthly ? Math.max(0, Math.min(100, Math.round(parseFloat(mMonthly[1] || mMonthly[2])))) : null;
          const mDailyReset = bodyText.match(/(?:每日重置|Daily reset)[\s:：·]*([^\n\r]{2,28})/i);
          const mMonthlyReset = bodyText.match(/(?:每月重置|Monthly reset)[\s:：·]*([^\n\r]{2,28})/i);
          const fmtDomReset = (m) => {
            if (!m || !m[1]) return null;
            const s = m[1].trim();
            return s ? (s.endsWith('重置') ? s : (s + ' 重置')) : null;
          };
          const d = dPct !== null
            ? {
                planLabel: '每日上限',
                planValue: '已使用 ' + dPct + '%',
                planSubtext: fmtDomReset(mDailyReset),
                planUsedPercent: dPct,
                extraLabel: mPct !== null ? '每月上限' : null,
                extraValue: mPct !== null ? ('已使用 ' + mPct + '%') : null,
                extraSubtext: mPct !== null ? fmtDomReset(mMonthlyReset) : null,
                extraUsedPercent: mPct
              }
            : {
                planLabel: '每月上限',
                planValue: '已使用 ' + mPct + '%',
                planSubtext: fmtDomReset(mMonthlyReset),
                planUsedPercent: mPct,
                extraLabel: null,
                extraValue: null,
                extraSubtext: null,
                extraUsedPercent: null
              };
          if (typeof window.__maamSaveDetail === 'function') window.__maamSaveDetail(d);
          return { text: d.planValue, pct: 100 - d.planUsedPercent, detail: d };
        }
        const creditEls = document.querySelectorAll('[class*="credit" i], [class*="usage" i], [data-testid*="credit"], [data-testid*="usage"]');
        for (const el of creditEls) {
          const txt = (el.innerText || '').trim();
          const m = txt.match(/(\d+(?:\.\d+)?)\s*\/\s*(\d+(?:\.\d+)?)/);
          if (m) {
            const cur = parseFloat(m[1]);
            const max = parseFloat(m[2]);
            if (max > 0) {
              const pct = Math.max(0, Math.min(100, Math.round((cur / max) * 100)));
              const d = {
                planLabel: 'Hark 用量',
                planValue: '已使用 ' + pct + '%',
                planSubtext: '当前 ' + cur + ' / ' + max,
                planUsedPercent: pct,
                extraLabel: null,
                extraValue: null,
                extraSubtext: null,
                extraUsedPercent: null
              };
              if (typeof window.__maamSaveDetail === 'function') window.__maamSaveDetail(d);
              return { text: d.planValue, pct: 100 - pct, detail: d };
            }
          }
        }
      }

      if (window.__maamQuota && window.__maamQuota.text && window.__maamQuota.text !== '剩余额度 100%') {
        return { text: window.__maamQuota.text, pct: window.__maamQuota.pct, detail: null };
      }
      return { text: '正在同步额度…', pct: null, detail: null };
    };

    const avatar = extractAvatar();
    const quota = extractQuota();

    const bad = /^(support|privacy|help|legal|press|noreply|no-reply|info|security|contact|abuse|feedback|sales|terms)@/i;
    const re = /[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}/g;
    const candidates = [];
    if (window.__maamApiEmail) candidates.push(window.__maamApiEmail);
    document.querySelectorAll('[data-email],[aria-label*="@"],[title*="@"],a[href^="mailto:"]').forEach((el) => {
      const raw = (el.getAttribute('data-email') || el.getAttribute('aria-label') || el.getAttribute('title') || el.getAttribute('href') || '').replace(/^mailto:/i, '');
      const m = raw.match(re);
      if (m) candidates.push(...m);
    });
    try {
      for (let i = 0; i < localStorage.length; i++) {
        const k = localStorage.key(i);
        const val = k ? localStorage.getItem(k) : '';
        if (val && val.includes('@') && val.length < 4000) {
          const m = val.match(re);
          if (m) candidates.push(...m);
        }
      }
    } catch (_) {}
    const textMatches = bodyText.match(re);
    if (textMatches) candidates.push(...textMatches);
    let foundEmail = '';
    for (const c of candidates) {
      const clean = c.toLowerCase();
      if (!bad.test(clean) && !clean.endsWith('@example.com') && !clean.endsWith('@sentry.io')) {
        foundEmail = clean;
        break;
      }
    }
    return JSON.stringify({
      auth: true,
      loggedOut: false,
      typed: typed || phone,
      email: foundEmail,
      avatar,
      quotaText: quota.text || '',
      quotaPct: quota.pct,
      quotaDetail: quota.detail || null,
      sessionState: detectSessionState(),
      pendingDetail: window.__maamPendingDetail || '',
      pageError: detectPageError(),
      pendingHotkey
    });
  } catch (_) {
    return JSON.stringify({ auth: false, loggedOut: false, typed: '', email: '', avatar: '', quotaText: '', quotaPct: null, quotaDetail: null, sessionState: 'unknown', pendingHotkey: null });
  }
})()"#;

/// 全局聊天搜索的页面脚本（WKWebView 的 evaluateJavaScript 不等 Promise，
/// 所以分两段：kickoff 把异步 fetch 挂到 window 全局上，poll 同步读取结果）。
/// 数据优先走站点自己的会话列表接口（与官方侧边栏同一数据源），
/// 拿不到时退回抓页面里的会话链接（DOM 兜底）。
const CHAT_SEARCH_KICKOFF_JS: &str = r#"(() => {
  window.__maamChatSearch = 'pending';
  (async () => {
    const done = (o) => {
      try { window.__maamChatSearch = JSON.stringify(o); }
      catch (_) { window.__maamChatSearch = '{"ok":false,"err":"stringify","items":[]}'; }
    };
    try {
      const r = await fetch('/api/session/list', {
        credentials: 'include',
        headers: { 'Accept': 'application/json' },
      });
      if (r.ok) {
        const j = await r.json();
        const arr = Array.isArray(j) ? j : (j.sessions || j.data || j.items || j.results || []);
        const items = [];
        for (const it of arr) {
          const id = it && (it.id || it.sessionId || it.session_id);
          if (!id) continue;
          items.push({
            id: String(id),
            title: String(it.title || it.name || ''),
            preview: String(it.preview || it.lastMessage || it.last_message || ''),
            updated: it.updatedAt || it.updated_at || it.lastActiveAt || it.last_active_at || it.createdAt || null,
          });
        }
        done({ ok: true, via: 'api', items });
        return;
      }
      done({ ok: false, err: 'http ' + r.status, items: [] });
    } catch (e) {
      try {
        const items = [];
        const seen = new Set();
        document.querySelectorAll('a[href]').forEach((a) => {
          const href = a.getAttribute('href') || '';
          const m = href.match(/\/(?:chat|sessions?)\/([A-Za-z0-9_-]{6,})/);
          if (m && !seen.has(m[1])) {
            seen.add(m[1]);
            items.push({ id: m[1], title: (a.textContent || '').trim().slice(0, 140), preview: '', updated: null });
          }
        });
        done({ ok: items.length > 0, via: 'dom', err: String(e), items });
      } catch (e2) {
        done({ ok: false, err: String(e2), items: [] });
      }
    }
  })();
  return 'started';
})()"#;

const CHAT_SEARCH_POLL_JS: &str = r#"(() => {
  const v = window.__maamChatSearch;
  return typeof v === 'string' ? v : 'pending';
})()"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChatSearchItem {
  id: String,
  #[serde(default)]
  title: String,
  #[serde(default)]
  preview: String,
  #[serde(default)]
  updated: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ChatSearchPayload {
  #[serde(default)]
  ok: bool,
  #[serde(default)]
  items: Vec<ChatSearchItem>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalChatHit {
  pub uuid: String,
  pub alias: String,
  pub session_id: String,
  pub title: String,
  pub preview: String,
  pub updated_at: Option<String>,
}

/// 批量导出结果：文件路径 + JSON 全文（前端可复制走通用剪贴板）+ 统计。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountsExportResult {
  pub path: String,
  pub json: String,
  pub account_count: usize,
  pub cookie_count: usize,
  pub failed: Vec<String>,
}

/// 批量导入文件结构（与导出 JSON 对应）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountsImportFile {
  #[serde(default)]
  custom_sites: Vec<CustomSiteDef>,
  #[serde(default)]
  accounts: Vec<ImportAccountEntry>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportAccountEntry {
  provider_id: String,
  #[serde(default)]
  alias: String,
  #[serde(default)]
  note: String,
  #[serde(default)]
  gd_domain: String,
  #[serde(default)]
  gd_cookie: String,
  #[serde(default)]
  cookies: Vec<crate::platform::CookieEntry>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalSearchResult {
  pub results: Vec<GlobalChatHit>,
  pub searched_count: usize,
  pub cached_count: usize,
  pub failed_aliases: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChatIndexEntry {
  items: Vec<ChatSearchItem>,
  updated_at_ms: u64,
}

/// 群聊里的外部 API 成员（OpenAI 兼容接口；key 只落盘，对界面只报 hasKey）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiMemberDef {
  pub id: String,
  pub name: String,
  pub base_url: String,
  pub api_key: String,
  pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupMsg {
  pub author: String,
  pub role: String,
  pub text: String,
  pub ts_ms: u64,
}

/// 多账号群聊定义（groups.json 落盘）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatGroupDef {
  pub id: String,
  pub name: String,
  pub member_keys: Vec<AccountKey>,
  pub api_members: Vec<ApiMemberDef>,
  /// parallel 并行讨论 / review 评审流 / relay A2A 接力
  pub mode: String,
  pub shared_context: String,
  pub transcript: Vec<GroupMsg>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiMemberView {
  pub id: String,
  pub name: String,
  pub base_url: String,
  pub model: String,
  pub has_key: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatGroupView {
  pub id: String,
  pub name: String,
  pub member_keys: Vec<AccountKey>,
  pub api_members: Vec<ApiMemberView>,
  pub mode: String,
  pub shared_context: String,
  pub transcript: Vec<GroupMsg>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupData {
  pub groups: Vec<ChatGroupView>,
  pub runs: HashMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiMemberInput {
  pub id: String,
  pub name: String,
  pub base_url: String,
  pub model: String,
  pub api_key: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupSaveInput {
  pub id: String,
  pub name: String,
  pub member_keys: Vec<AccountKey>,
  pub api_members: Vec<ApiMemberInput>,
  pub mode: String,
  pub shared_context: String,
}

/// 用户自定义服务定义（custom-sites.json 落盘；注册进 providers 注册表后
/// 与内置服务走同一套账号/视图流程）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomSiteDef {
  pub id: String,
  pub name: String,
  pub entry_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChatIndexRecord {
  provider: String,
  uuid: String,
  updated_at_ms: u64,
  items: Vec<ChatSearchItem>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagerSnapshot {
  pub platform: &'static str,
  pub providers: Vec<ProviderInfo>,
  pub accounts: Vec<AccountRecord>,
  pub selected_provider_id: ProviderId,
  pub active_account: Option<AccountKey>,
  pub switching_account: Option<AccountKey>,
  pub warm_accounts: Vec<AccountKey>,
  pub last_committed: Option<AccountKey>,
  pub pending_cleanup: Vec<AccountKey>,
  pub conflicts: Vec<ConflictItem>,
  pub notice: Option<String>,
  pub modal_active: bool,
  pub proxy_url: Option<String>,
  pub warm_view_limit: Option<u32>,
  pub proxy_follow_system: bool,
  pub auto_approve: bool,
  pub warm_view_count: u32,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
struct PendingExternalAuth {
  account_key: AccountKey,
  switch_seq: u64,
  nonce: String,
}

#[cfg(desktop)]
struct WarmDesktopEntry {
  account_key: AccountKey,
  view_instance_id: u64,
  webview_label: String,
  popup_label: Option<String>,
  paint_ready: bool,
  last_url: Option<Url>,
  captured_identity_hint: Option<String>,
  watcher_running: bool,
  last_used_ms: u64,
  created_ms: u64,
  alive_flag: Arc<AtomicBool>,
}

struct ActiveSessionSlot {
  account_key: AccountKey,
  view_instance_id: u64,
  #[cfg_attr(desktop, allow(dead_code))]
  switch_seq: u64,
  committed: bool,
}

struct InnerState {
  store_path: PathBuf,
  app_data_dir: PathBuf,
  store: AccountsStoreFile,
  conflicts: Vec<ConflictItem>,
  selected_provider_id: ProviderId,
  active_slot: Option<ActiveSessionSlot>,
  last_active_per_provider: HashMap<ProviderId, AccountKey>,
  #[cfg(desktop)]
  warm_pool: HashMap<AccountKey, WarmDesktopEntry>,
  #[cfg(desktop)]
  warm_ttl_evicted_ms: HashMap<AccountKey, u64>,
  #[cfg(desktop)]
  prewarm_failed: HashSet<AccountKey>,
  pending_external_auth: Option<PendingExternalAuth>,
  notice: Option<String>,
  modal_active: bool,
  quota_miss: HashMap<AccountKey, u32>,
  session_states: HashMap<AccountKey, String>,
  pending_details: HashMap<AccountKey, String>,
  page_errors: HashSet<AccountKey>,
  done_notes: Vec<(String, u64)>,
  chat_index: HashMap<AccountKey, ChatIndexEntry>,
  /// iOS 原生返回按钮的按账号位置（uuid -> 窗口坐标 x/y），存 mobile-chrome.json。
  back_btn_positions: HashMap<String, (f64, f64)>,
  #[cfg(desktop)]
  transient_probes: HashSet<(AccountKey, u64)>,
  #[cfg(desktop)]
  quota_probe_cursor: usize,
  #[cfg(desktop)]
  quota_probe_running: bool,
  chat_search_running: bool,
  custom_sites: Vec<CustomSiteDef>,
  groups: Vec<ChatGroupDef>,
  group_runs: HashMap<String, String>,
}

/// 新式通知通道投递失败过的标记（进程内）：旧通道登记后新式状态可能
/// 显示已授权、实际投递仍被系统拒绝，失败一次就记住，后续直接走旧通道。
static UN_DELIVERY_BROKEN: AtomicBool = AtomicBool::new(false);

pub struct SessionManager {
  current_seq: Arc<AtomicU64>,
  active_view_id: Arc<AtomicU64>,
  view_counter: AtomicU64,
  last_sync_timestamp: AtomicU64,
  inner: Mutex<InnerState>,
  initial_window_geometry: Option<crate::storage::WindowGeometry>,
}

impl SessionManager {
  pub fn new(app_data_dir: PathBuf) -> Self {
    let store_path = app_data_dir.join("accounts.json");
    let custom_sites = Self::load_custom_sites_file(&app_data_dir);
    crate::providers::register_custom_providers(
      custom_sites
        .iter()
        .filter_map(|d| crate::providers::make_custom_spec(&d.id, &d.name, &d.entry_url))
        .collect(),
    );
    let loaded = load_or_migrate_store(&store_path);
    let initial_window_geometry = loaded.store.window_geometry;
    let initial_provider = loaded
      .store
      .last_committed
      .as_ref()
      .map(|k| k.provider_id.clone())
      .filter(|pid| get_provider(pid).info.enabled)
      .unwrap_or(ProviderId::muse());

    let chat_index = Self::load_chat_index_file(&app_data_dir);
    let back_btn_positions = Self::load_back_btn_positions_file(&app_data_dir);
    let groups = Self::load_groups_file(&app_data_dir);

    Self {
      current_seq: Arc::new(AtomicU64::new(1)),
      active_view_id: Arc::new(AtomicU64::new(0)),
      view_counter: AtomicU64::new(1),
      last_sync_timestamp: AtomicU64::new(0),
      initial_window_geometry,
      inner: Mutex::new(InnerState {
        store_path,
        app_data_dir,
        store: loaded.store,
        conflicts: loaded.conflicts,
        selected_provider_id: initial_provider,
        active_slot: None,
        last_active_per_provider: HashMap::new(),
        #[cfg(desktop)]
        warm_pool: HashMap::new(),
        #[cfg(desktop)]
        warm_ttl_evicted_ms: HashMap::new(),
        #[cfg(desktop)]
        prewarm_failed: HashSet::new(),
        pending_external_auth: None,
        notice: loaded.startup_notice,
        modal_active: false,
        quota_miss: HashMap::new(),
        session_states: HashMap::new(),
        pending_details: HashMap::new(),
        page_errors: HashSet::new(),
        done_notes: Vec::new(),
        chat_index,
        back_btn_positions,
        #[cfg(desktop)]
        transient_probes: HashSet::new(),
        #[cfg(desktop)]
        quota_probe_cursor: 0,
        #[cfg(desktop)]
        quota_probe_running: false,
        chat_search_running: false,
        custom_sites,
        groups,
        group_runs: HashMap::new(),
      }),
    }
  }

  /// 启动时读到的已保存窗口几何（供 setup 恢复窗口大小/位置）。
  pub fn initial_window_geometry(&self) -> Option<crate::storage::WindowGeometry> {
    self.initial_window_geometry
  }

  /// 保存窗口几何到 accounts.json（值未变化时跳过写盘）。
  pub async fn save_window_geometry(&self, geo: crate::storage::WindowGeometry) {
    let mut locked = self.inner.lock().await;
    if locked.store.window_geometry == Some(geo) {
      return;
    }
    locked.store.window_geometry = Some(geo);
    let _ = save_store_atomic(&locked.store_path, &locked.store);
  }

  fn snapshot_from_locked(locked: &InnerState) -> ManagerSnapshot {
    let (active_account, switching_account) = match &locked.active_slot {
      Some(slot) if slot.committed => (Some(slot.account_key.clone()), None),
      Some(slot) => (None, Some(slot.account_key.clone())),
      None => (None, None),
    };

    #[cfg(desktop)]
    let warm_accounts = locked
      .warm_pool
      .values()
      .filter(|e| e.paint_ready)
      .map(|e| e.account_key.clone())
      .collect::<Vec<_>>();
    #[cfg(not(desktop))]
    let warm_accounts: Vec<AccountKey> = Vec::new();

    let mut snapshot_accounts = locked.store.accounts.clone();
    snapshot_accounts.sort_by_key(|a| a.sort_order);
    for acc in &mut snapshot_accounts {
      let k = AccountKey {
        provider_id: acc.provider_id.clone(),
        uuid: acc.uuid.clone(),
      };
      acc.quota_stale = locked.quota_miss.get(&k).map(|n| *n >= 3).unwrap_or(false);
      // GLaDOS Cookie 同样只落盘。
      acc.gd_cookie = String::new();
      acc.import_cookie = String::new();
      acc.session_state = locked
        .session_states
        .get(&k)
        .cloned()
        .unwrap_or_else(|| "unknown".to_string());
      acc.pending_detail = locked
        .pending_details
        .get(&k)
        .cloned()
        .unwrap_or_default();
      acc.page_error = locked.page_errors.contains(&k);
      #[cfg(desktop)]
      if locked.prewarm_failed.contains(&k) {
        acc.view_error = true;
      }
    }

    #[cfg(desktop)]
    let warm_view_count = locked.warm_pool.len() as u32
      + if locked.active_slot.is_some() { 1 } else { 0 };
    #[cfg(not(desktop))]
    let warm_view_count = 0u32;

    ManagerSnapshot {
      platform: current_platform_name(),
      providers: all_provider_infos(),
      accounts: snapshot_accounts,
      selected_provider_id: locked.selected_provider_id.clone(),
      active_account,
      switching_account,
      warm_accounts,
      last_committed: locked.store.last_committed.clone(),
      pending_cleanup: locked.store.pending_cleanup.clone(),
      conflicts: locked.conflicts.clone(),
      notice: locked.notice.clone(),
      modal_active: locked.modal_active,
      proxy_url: locked.store.proxy_url.clone(),
      warm_view_limit: locked.store.warm_view_limit,
      proxy_follow_system: locked.store.proxy_follow_system,
      auto_approve: locked.store.auto_approve,
      warm_view_count,
    }
  }

  fn emit_snapshot(&self, app: &AppHandle, snap: &ManagerSnapshot) {
    let _ = app.emit("manager-state-changed", snap);
    Self::refresh_tray_menu(app, snap);
  }

  /// 同步菜单栏（托盘）菜单：账号列表（点击直接切换）+ 显示窗口 / 退出。
  #[cfg(not(desktop))]
  pub fn refresh_tray_menu(_app: &AppHandle, _snap: &ManagerSnapshot) {}

  #[cfg(desktop)]
  pub fn refresh_tray_menu(app: &AppHandle, snap: &ManagerSnapshot) {
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
    let Some(tray) = app.tray_by_id("main-tray") else {
      return;
    };

    let mut account_items: Vec<MenuItem<tauri::Wry>> = Vec::new();
    for acc in &snap.accounts {
      let is_active = snap
        .active_account
        .as_ref()
        .map(|k| k.provider_id == acc.provider_id && k.uuid == acc.uuid)
        .unwrap_or(false);
      let state_text = if acc.provider_id == ProviderId::glados() {
        match acc.auth_state {
          crate::storage::AuthState::LoggedOut => "Cookie 已失效".to_string(),
          _ => match acc.gd_left_days {
            Some(d) if d >= 1.0 => format!("剩余 {} 天", d.round() as i64),
            Some(d) if d > 0.0 => "剩余不足 1 天".to_string(),
            Some(_) => "已过期".to_string(),
            None => "状态待同步".to_string(),
          },
        }
      } else {
        match acc.auth_state {
          crate::storage::AuthState::LoggedOut => "未登录".to_string(),
          _ => match acc.quota_percent {
            Some(0) => "额度已用尽".to_string(),
            Some(p) => format!("剩余 {p}%"),
            None => "额度未知".to_string(),
          },
        }
      };
      let note_suffix = {
        let n = acc.note.trim();
        if n.is_empty() {
          String::new()
        } else {
          format!("（{}）", n.chars().take(12).collect::<String>())
        }
      };
      let session_suffix = match acc.session_state.as_str() {
        "waiting" => " · 待审批",
        "working" => " · 工作中",
        "done" => " · 已完成",
        _ => "",
      };
      let label = format!(
        "{}{}{} · {}{}",
        if is_active { "✓ " } else { "" },
        acc.alias,
        note_suffix,
        state_text,
        session_suffix
      );
      if let Ok(item) = MenuItem::with_id(
        app,
        format!("tray-acc:{}", acc.uuid),
        label,
        true,
        None::<&str>,
      ) {
        account_items.push(item);
      }
    }

    let show_item = MenuItem::with_id(app, "tray-show", "显示叠号", true, None::<&str>);
    let quit_item = MenuItem::with_id(app, "tray-quit", "退出叠号", true, None::<&str>);
    let (Ok(show_item), Ok(quit_item)) = (show_item, quit_item) else {
      return;
    };
    let sep1 = PredefinedMenuItem::separator(app);
    let sep2 = PredefinedMenuItem::separator(app);
    let (Ok(sep1), Ok(sep2)) = (sep1, sep2) else {
      return;
    };

    let mut refs: Vec<&dyn tauri::menu::IsMenuItem<tauri::Wry>> = Vec::new();
    for item in &account_items {
      refs.push(item);
    }
    if !account_items.is_empty() {
      refs.push(&sep1);
    }
    refs.push(&show_item);
    refs.push(&sep2);
    refs.push(&quit_item);

    if let Ok(menu) = Menu::with_items(app, &refs) {
      let _ = tray.set_menu(Some(menu));
    }

    let tooltip = match snap
      .active_account
      .as_ref()
      .and_then(|k| snap.accounts.iter().find(|a| a.uuid == k.uuid))
    {
      Some(acc) => match acc.quota_percent {
        Some(p) => format!("叠号 · 当前 {}（剩余 {p}%）", acc.alias),
        None => format!("叠号 · 当前 {}", acc.alias),
      },
      None => "叠号".to_string(),
    };
    let _ = tray.set_tooltip(Some(tooltip));
  }

  pub async fn get_snapshot(&self) -> ManagerSnapshot {
    let locked = self.inner.lock().await;
    Self::snapshot_from_locked(&locked)
  }

  /// macOS 唤醒崩溃缓解（v0.10.2）：2026-11-29 的崩溃报告显示，进程是被
  /// Network.framework 自己的 networkd settings 通知回调杀死的——唤醒时
  /// 系统广播网络配置变化，回调持锁期间懒创建隐式 nw_context、又去读
  /// 设置，递归抢同一把 os_unfair_lock 触发 abort（报告 ASI 原文
  /// "Trying to recursively lock an os_unfair_lock"），崩溃时应用自身
  /// 线程全部空闲。对策：启动时在正常线程上主动创建并启动一个
  /// NWPathMonitor，把这条懒初始化在启动阶段消费掉，唤醒回调里不再
  /// 走 init 路径。全程 best-effort：类缺失（旧系统）静默跳过。
  #[cfg(target_os = "macos")]
  fn init_network_path_monitor() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
      extern "C" {
        fn dispatch_queue_create(
          label: *const std::os::raw::c_char,
          attr: *mut std::ffi::c_void,
        ) -> *mut std::ffi::c_void;
      }
      let Some(cls) = objc2::runtime::AnyClass::get(c"NWPathMonitor") else {
        return;
      };
      let monitor: objc2::rc::Retained<objc2::runtime::AnyObject> = objc2::msg_send![cls, new];
      let label = std::ffi::CString::new("com.maam.network-monitor").unwrap();
      let queue = dispatch_queue_create(label.as_ptr(), std::ptr::null_mut());
      if queue.is_null() {
        return;
      }
      let _: () = objc2::msg_send![&monitor, startWithQueue: queue];
      // 进程级保活：监视器活到进程结束即可，故意不释放。
      std::mem::forget(monitor);
    });
  }

  pub async fn run_startup_tasks(self: &Arc<Self>, app: &AppHandle) {

    #[cfg(target_os = "macos")]
    Self::init_network_path_monitor();

    self.ensure_notification_authorization(app).await;

    self.retry_pending_cleanups(app).await;

    let mgr_periodic = Arc::clone(self);
    let app_periodic = app.clone();
    tauri::async_runtime::spawn(async move {
      let period = tokio::time::Duration::from_secs(5 * 60);
      let mut interval = tokio::time::interval(period);
      interval.tick().await;
      let mut last_wall = std::time::SystemTime::now();
      loop {
        interval.tick().await;
        // 唤醒检测：墙钟跳变远超周期说明机器刚从待机醒来，等网络与系统
        // 服务安定 20 秒再同步，避免唤醒瞬间一堆网络动作扎堆。
        let now_wall = std::time::SystemTime::now();
        let gap = now_wall.duration_since(last_wall).unwrap_or(period);
        last_wall = now_wall;
        if gap > period * 3 {
          tokio::time::sleep(std::time::Duration::from_secs(20)).await;
          last_wall = std::time::SystemTime::now();
        }
        mgr_periodic.trigger_silent_sync(&app_periodic, false).await;
      }
    });

    let mgr_done = Arc::clone(self);
    let app_done = app.clone();
    tauri::async_runtime::spawn(async move {
      let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(5 * 60));
      interval.tick().await;
      loop {
        interval.tick().await;
        mgr_done.flush_done_notes(&app_done).await;
      }
    });

    let candidate = {
      let mut locked = self.inner.lock().await;
      if !locked.conflicts.is_empty() || locked.notice.is_some() {
        None
      } else if let Some(key) = locked.store.last_committed.clone() {
        let in_cleanup = locked.store.pending_cleanup.contains(&key);
        let exists = locked
          .store
          .accounts
          .iter()
          .any(|a| a.provider_id == key.provider_id && a.uuid == key.uuid);
        let enabled = get_provider(&key.provider_id).info.enabled;
        if in_cleanup || !exists {
          locked.store.last_committed = None;
          let _ = save_store_atomic(&locked.store_path, &locked.store);
          locked.notice = Some("上次记录的账号键不存在或已清理，已回到管理页".to_string());
          None
        } else if !enabled {
          None
        } else {
          locked.selected_provider_id = key.provider_id.clone();
          Some(key)
        }
      } else {
        None
      }
    };

    #[cfg(desktop)]
    {
      if let Some(key) = candidate {
        let _ = self.switch_account_internal(app, key, true).await;
      } else {
        let snap = self.get_snapshot().await;
        self.emit_snapshot(app, &snap);
      }
    }
    #[cfg(not(desktop))]
    {
      let snap = self.get_snapshot().await;
      self.emit_snapshot(app, &snap);
    }

    #[cfg(desktop)]
    {
      let mgr_prewarm = Arc::clone(self);
      let app_prewarm = app.clone();
      tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(2000)).await;
        mgr_prewarm.prewarm_next_cold_account(&app_prewarm).await;
      });
    }
  }

  async fn retry_pending_cleanups(&self, app: &AppHandle) {
    let keys = {
      let locked = self.inner.lock().await;
      locked.store.pending_cleanup.clone()
    };
    if keys.is_empty() {
      return;
    }

    for key in keys {
      let deleted = self.delete_profile_for_key(app, &key.uuid).await;
      if deleted.is_ok() {
        let mut locked = self.inner.lock().await;
        locked.store.pending_cleanup.retain(|k| k != &key);
        let _ = save_store_atomic(&locked.store_path, &locked.store);
      }
    }
  }

  async fn delete_profile_for_key(&self, app: &AppHandle, uuid_str: &str) -> Result<(), String> {
    let app_data_dir = {
      let locked = self.inner.lock().await;
      locked.app_data_dir.clone()
    };
    platform::delete_desktop_profile(app, &app_data_dir, uuid_str).await
  }

  #[cfg(desktop)]
  fn close_warm_entry(app: &AppHandle, entry: WarmDesktopEntry) {
    entry.alive_flag.store(false, Ordering::SeqCst);
    if let Some(popup_label) = entry.popup_label {
      if let Some(popup_win) = app.get_webview_window(&popup_label) {
        let _ = popup_win.close();
      }
    }
    if let Some(wv) = app.get_webview(&entry.webview_label) {
      let _ = wv.hide();
      let _ = wv.close();
    }
  }

  #[cfg(desktop)]
  fn warm_limit(locked: &InnerState) -> usize {
    match locked.store.warm_view_limit {
      Some(0) => usize::MAX,
      Some(n) => (n as usize).clamp(1, 32),
      None => DEFAULT_WARM_DESKTOP_VIEWS,
    }
  }

  /// 哪些服务商的视图值得保活：Muse 页面重、加载慢且会话探针依赖活视图；
  /// GLaDOS 控制台轻、状态数据走 API 刷新，离开前台即关、不进暖池。
  #[cfg(desktop)]
  fn provider_warm_eligible(provider_id: &ProviderId) -> bool {
    provider_id == &ProviderId::muse()
  }

  /// 回收闲置超时的暖视图（TTL）：跳过前台视图，跳过工作中 / 待审批的账号
  /// （这类视图的探针还在跟踪状态跃迁）。回收时刻记入冷却表，自动预热在
  /// 冷却期内不会把刚关掉的账号又拉起来；冷却表顺手清掉过期条目防增长。
  #[cfg(desktop)]
  fn evict_expired_warm_views(app: &AppHandle, locked: &mut InnerState) {
    let now = now_ms();
    let active_key = locked.active_slot.as_ref().map(|s| s.account_key.clone());
    let expired: Vec<AccountKey> = locked
      .warm_pool
      .iter()
      .filter(|(k, entry)| {
        Some(*k) != active_key.as_ref()
          && now.saturating_sub(entry.last_used_ms.max(entry.created_ms)) > WARM_VIEW_TTL_MS
          && !matches!(
            locked.session_states.get(*k).map(|s| s.as_str()),
            Some("working") | Some("waiting")
          )
      })
      .map(|(k, _)| k.clone())
      .collect();
    for key in expired {
      if let Some(entry) = locked.warm_pool.remove(&key) {
        locked.warm_ttl_evicted_ms.insert(key, now);
        Self::close_warm_entry(app, entry);
      }
    }
    locked
      .warm_ttl_evicted_ms
      .retain(|_, ts| now.saturating_sub(*ts) <= WARM_TTL_EVICT_COOLDOWN_MS);
  }

  #[cfg(desktop)]
  fn evict_warm_pool_if_needed(
    app: &AppHandle,
    locked: &mut InnerState,
    protect: Option<&AccountKey>,
    max_len: usize,
  ) {
    while locked.warm_pool.len() > max_len {
      let victim_key = locked
        .warm_pool
        .iter()
        .filter(|(k, _)| {
          Some(*k) != protect && locked.active_slot.as_ref().map(|s| &s.account_key) != Some(*k)
        })
        .min_by_key(|(_, entry)| (entry.last_used_ms, entry.view_instance_id))
        .map(|(k, _)| k.clone());
      let Some(victim) = victim_key else {
        break;
      };
      if let Some(entry) = locked.warm_pool.remove(&victim) {
        Self::close_warm_entry(app, entry);
      }
    }
  }

  async fn hide_foreground_slot(&self, app: &AppHandle, next_seq: u64, locked: &mut InnerState) {
    locked.pending_external_auth = None;
    self.active_view_id.store(0, Ordering::SeqCst);
    if let Some(old_slot) = locked.active_slot.take() {
      #[cfg(desktop)]
      {
        let _ = next_seq;
        if !Self::provider_warm_eligible(&old_slot.account_key.provider_id) {
          // 不保活的服务商（GLaDOS）：离开前台直接关视图，
          // 状态靠 API 刷新，下次打开冷加载，不占暖池名额。
          if let Some(entry) = locked.warm_pool.remove(&old_slot.account_key) {
            Self::close_warm_entry(app, entry);
          }
        } else if let Some(entry) = locked.warm_pool.get_mut(&old_slot.account_key) {
          if let Some(popup_label) = entry.popup_label.take() {
            if let Some(popup_win) = app.get_webview_window(&popup_label) {
              let _ = popup_win.close();
            }
          }
          if let Some(wv) = app.get_webview(&entry.webview_label) {
            let _ = wv.hide();
          }
        }
      }
    }
    #[cfg(desktop)]
    {
      if let Some(main_win) = app.get_window("main") {
        let _ = main_win.set_title(APP_TITLE);
      }
      Self::apply_desktop_layout_locked(app, locked);
    }
  }

  #[cfg(desktop)]
  fn set_right_webview_input_frozen(webview: &tauri::Webview, frozen: bool) {
    if frozen {
      let _ = webview.eval(
        r#"(() => {
          try {
            document.documentElement.inert = true;
            document.activeElement?.blur?.();
            if (!document.getElementById('__mgr_freeze_shield__')) {
              const s = document.createElement('div');
              s.id = '__mgr_freeze_shield__';
              s.style.cssText = 'position:fixed;inset:0;z-index:2147483647;background:transparent;cursor:not-allowed;';
              for (const ev of ['mousedown','mouseup','click','keydown','keyup','keypress','focusin','wheel','touchstart']) {
                s.addEventListener(ev, (e) => { e.stopImmediatePropagation(); e.preventDefault(); }, true);
              }
              document.documentElement.appendChild(s);
            }
          } catch (_) {}
        })()"#,
      );
    } else {
      let _ = webview.eval(
        r#"(() => {
          try {
            document.documentElement.inert = false;
            document.getElementById('__mgr_freeze_shield__')?.remove();
          } catch (_) {}
        })()"#,
      );
    }
  }

  #[cfg(desktop)]
  fn apply_desktop_layout_locked(app: &AppHandle, locked: &InnerState) {
    let Some(main_win) = app.get_window("main") else {
      return;
    };
    let Ok(phys_size) = main_win.inner_size() else {
      return;
    };
    let Ok(scale) = main_win.scale_factor() else {
      return;
    };
    let win_w = (phys_size.width as f64) / scale;
    let win_h = (phys_size.height as f64) / scale;

    let active_committed_label = locked.active_slot.as_ref().and_then(|slot| {
      if slot.committed {
        locked
          .warm_pool
          .get(&slot.account_key)
          .map(|e| e.webview_label.clone())
      } else {
        None
      }
    });

    for entry in locked.warm_pool.values() {
      if Some(&entry.webview_label) != active_committed_label.as_ref() {
        if let Some(wv) = app.get_webview(&entry.webview_label) {
          let _ = wv.hide();
        }
      }
    }

    if let Some(active_label) = active_committed_label {
      let left_w = win_w.min(LEFT_PANE_WIDTH);
      let right_w = (win_w - left_w).max(0.0);

      if let Some(mgr_wv) = app.get_webview("manager") {
        let _ = mgr_wv.set_bounds(tauri::Rect {
          position: tauri::LogicalPosition::new(0.0, 0.0).into(),
          size: tauri::LogicalSize::new(left_w, win_h).into(),
        });
      }

      if let Some(acc_wv) = app.get_webview(&active_label) {
        if right_w <= 1.0 {
          let _ = acc_wv.hide();
        } else {
          let _ = acc_wv.set_bounds(tauri::Rect {
            position: tauri::LogicalPosition::new(left_w, 0.0).into(),
            size: tauri::LogicalSize::new(right_w, win_h).into(),
          });
          let _ = acc_wv.show();
        }
        Self::set_right_webview_input_frozen(&acc_wv, locked.modal_active);
        if locked.modal_active {
          if let Some(mgr_wv) = app.get_webview("manager") {
            let _ = mgr_wv.set_focus();
          }
        }
      }
    } else if let Some(mgr_wv) = app.get_webview("manager") {
      let _ = mgr_wv.set_bounds(tauri::Rect {
        position: tauri::LogicalPosition::new(0.0, 0.0).into(),
        size: tauri::LogicalSize::new(win_w, win_h).into(),
      });
    }
  }

  #[cfg(desktop)]
  pub async fn recompute_desktop_bounds(&self, app: &AppHandle) {
    let locked = self.inner.lock().await;
    Self::apply_desktop_layout_locked(app, &locked);
  }

  pub async fn select_provider(
    self: &Arc<Self>,
    app: &AppHandle,
    raw_provider: &str,
  ) -> Result<ManagerSnapshot, String> {
    let provider_id = ProviderId::parse(raw_provider).ok_or_else(|| "无效的服务标识".to_string())?;
    let next_seq = self.current_seq.fetch_add(1, Ordering::SeqCst) + 1;

    #[cfg(desktop)]
    let warm_restore = {
      let mut locked = self.inner.lock().await;
      locked.selected_provider_id = provider_id.clone();
      self.hide_foreground_slot(app, next_seq, &mut locked).await;
      if get_provider(&provider_id).info.enabled && locked.conflicts.is_empty() {
        locked
          .last_active_per_provider
          .get(&provider_id)
          .cloned()
          .filter(|k| {
            locked
              .warm_pool
              .get(k)
              .map(|e| e.paint_ready)
              .unwrap_or(false)
              && locked
                .store
                .accounts
                .iter()
                .any(|a| a.provider_id == k.provider_id && a.uuid == k.uuid)
          })
      } else {
        None
      }
    };

    #[cfg(desktop)]
    {
      if let Some(restore_key) = warm_restore {
        return self.switch_account_internal(app, restore_key, false).await;
      }
      Ok(self.get_snapshot().await)
    }
    #[cfg(not(desktop))]
    {
      let mut locked = self.inner.lock().await;
      locked.selected_provider_id = provider_id.clone();
      Ok(Self::snapshot_from_locked(&locked))
    }
  }

  pub async fn add_account(
    self: &Arc<Self>,
    app: &AppHandle,
    raw_provider: &str,
    raw_alias: &str,
    import_cookie: &str,
  ) -> Result<ManagerSnapshot, String> {
    let provider_id = ProviderId::parse(raw_provider).ok_or_else(|| "无效的服务标识".to_string())?;
    if !get_provider(&provider_id).info.enabled {
      return Err(format!(
        "{} 当前待接入，暂不支持添加内嵌账号",
        get_provider(&provider_id).info.name
      ));
    }
    let import_cookie = import_cookie.trim().to_string();
    if !import_cookie.is_empty() {
      let spec = get_provider(&provider_id);
      let primary = spec.allowed_hosts.first().cloned().unwrap_or_default();
      if parse_imported_cookies(&import_cookie, &spec.allowed_hosts, &primary).is_empty() {
        return Err(
          "没有从粘贴内容里解析到该服务可用的 Cookie（支持 JSON 数组 / cookies.txt / Cookie 请求头）"
            .to_string(),
        );
      }
    }
    let trimmed = raw_alias.trim();
    let (alias, auto_alias) = if trimmed.is_empty() {
      ("待登录账号".to_string(), true)
    } else {
      (trimmed.to_string(), false)
    };

    let created_key = {
      let mut locked = self.inner.lock().await;
      if !locked.conflicts.is_empty() {
        return Err("请先处理 UUID 归属冲突后再新增账号".to_string());
      }

      let uuid = loop {
        let candidate = Uuid::new_v4().hyphenated().to_string();
        let used_in_accounts = locked.store.accounts.iter().any(|a| a.uuid == candidate);
        let used_in_cleanup = locked.store.pending_cleanup.iter().any(|k| k.uuid == candidate);
        if !used_in_accounts && !used_in_cleanup {
          break candidate;
        }
      };

      let next_sort_order = locked
        .store
        .accounts
        .iter()
        .map(|a| a.sort_order)
        .max()
        .unwrap_or(-1024)
        + 1024;
      locked.store.accounts.push(AccountRecord {
        provider_id: provider_id.clone(),
        uuid: uuid.clone(),
        alias,
        created_at_ms: now_ms(),
        auto_alias,
        avatar_url: None,
        quota_text: None,
        quota_percent: None,
        quota_detail: None,
        auth_state: AuthState::LoggedOut,
        quota_synced_at_ms: None,
        quota_stale: false,
        note: String::new(),
        session_state: "unknown".to_string(),
        pending_detail: String::new(),
        view_error: false,
        sort_order: next_sort_order,
        gd_cookie: String::new(),
        gd_domain: String::new(),
        gd_left_days: None,
        gd_points: None,
        gd_streak: None,
        gd_synced_at_ms: None,
        gd_error: String::new(),
        import_cookie,
        page_error: false,
      });
      save_store_atomic(&locked.store_path, &locked.store)?;
      locked.selected_provider_id = provider_id.clone();
      AccountKey { provider_id, uuid }
    };

    self.switch_to(app, created_key, false).await
  }

  pub async fn rename_account(
    &self,
    app: &AppHandle,
    raw_provider: &str,
    raw_uuid: &str,
    raw_alias: &str,
  ) -> Result<ManagerSnapshot, String> {
    let provider_id = ProviderId::parse(raw_provider).ok_or_else(|| "无效的服务标识".to_string())?;
    let uuid = normalize_uuid(raw_uuid).ok_or_else(|| "无效的账号 UUID".to_string())?;
    let alias = raw_alias.trim();
    if alias.is_empty() {
      return Err("账号别名不能为空".to_string());
    }

    let mut locked = self.inner.lock().await;
    let target = locked
      .store
      .accounts
      .iter_mut()
      .find(|a| a.provider_id == provider_id && a.uuid == uuid)
      .ok_or_else(|| "未找到匹配的账号记录，拒绝跨服务改名".to_string())?;
    target.alias = alias.to_string();
    target.auto_alias = false;
    save_store_atomic(&locked.store_path, &locked.store)?;

    if let Some(slot) = &locked.active_slot {
      if slot.committed && slot.account_key.provider_id == provider_id && slot.account_key.uuid == uuid {
        let title = format!("{} · {}", get_provider(&provider_id).info.short_name, alias);
        #[cfg(desktop)]
        if let Some(main_win) = app.get_window("main") {
          let _ = main_win.set_title(&title);
        }
      }
    }

    Ok(Self::snapshot_from_locked(&locked))
  }

  /// 设置账号备注（自由文本，最多 200 字；与别名分开保存）。
  pub async fn set_account_note(
    &self,
    raw_provider: &str,
    raw_uuid: &str,
    raw_note: &str,
  ) -> Result<ManagerSnapshot, String> {
    let provider_id = ProviderId::parse(raw_provider).ok_or_else(|| "无效的服务标识".to_string())?;
    let uuid = normalize_uuid(raw_uuid).ok_or_else(|| "无效的账号 UUID".to_string())?;
    let note: String = raw_note.trim().chars().take(200).collect();

    let mut locked = self.inner.lock().await;
    let target = locked
      .store
      .accounts
      .iter_mut()
      .find(|a| a.provider_id == provider_id && a.uuid == uuid)
      .ok_or_else(|| "未找到匹配的账号记录".to_string())?;
    target.note = note;
    save_store_atomic(&locked.store_path, &locked.store)?;
    Ok(Self::snapshot_from_locked(&locked))
  }

  /// 重试某个预热失败账号的视图：清掉失败标记并重新预热。
  #[cfg(not(desktop))]
  pub async fn retry_account_view(
    self: &Arc<Self>,
    _app: &AppHandle,
    _raw_provider: &str,
    _raw_uuid: &str,
  ) -> Result<ManagerSnapshot, String> {
    Ok(self.get_snapshot().await)
  }

  #[cfg(desktop)]
  pub async fn retry_account_view(
    self: &Arc<Self>,
    app: &AppHandle,
    raw_provider: &str,
    raw_uuid: &str,
  ) -> Result<ManagerSnapshot, String> {
    let provider_id = ProviderId::parse(raw_provider).ok_or_else(|| "无效的服务标识".to_string())?;
    let uuid = normalize_uuid(raw_uuid).ok_or_else(|| "无效的账号 UUID".to_string())?;
    let key = AccountKey {
      provider_id: provider_id.clone(),
      uuid: uuid.clone(),
    };
    let account = {
      let mut locked = self.inner.lock().await;
      locked.prewarm_failed.remove(&key);
      locked
        .store
        .accounts
        .iter()
        .find(|a| a.provider_id == provider_id && a.uuid == uuid)
        .cloned()
        .ok_or_else(|| "未找到匹配的账号记录".to_string())?
    };
    let mgr = Arc::clone(self);
    let app_handle = app.clone();
    tauri::async_runtime::spawn(async move {
      let _ = mgr.prewarm_desktop_account(&app_handle, account).await;
    });
    Ok(self.get_snapshot().await)
  }

  /// 全部刷新：已就绪视图立即刷新额度，冷账号重置轮换游标并启动一轮临时探测。
  pub async fn refresh_all_quotas(
    self: &Arc<Self>,
    app: &AppHandle,
  ) -> Result<ManagerSnapshot, String> {
    {
      let mut locked = self.inner.lock().await;
      #[cfg(desktop)]
      {
        locked.quota_probe_cursor = 0;
      }
      locked.quota_miss.clear();
    }
    self.trigger_silent_sync(app, true).await;
    Ok(self.get_snapshot().await)
  }

  /// 会话状态跃迁处理：探针回报 working / waiting / active / idle，
  /// 本方法结合上一状态推导 done（工作中→静止）与 idle（done→静止），
  /// 进入「待审批」或「已完成」时发系统通知（当前前台账号不打扰）。
  async fn apply_session_state(
    self: &Arc<Self>,
    app: &AppHandle,
    key: AccountKey,
    raw: &str,
    pending_detail: &str,
  ) {
    let raw = match raw {
      "working" | "waiting" | "active" | "idle" => raw,
      _ => return,
    };
    let snap_notice = {
      let mut locked = self.inner.lock().await;
      let prev = locked
        .session_states
        .get(&key)
        .cloned()
        .unwrap_or_else(|| "unknown".to_string());
      let next = match (prev.as_str(), raw) {
        ("working", "active") => "done",
        (_, "active") => "idle",
        (_, s) => s,
      };
      if next == "waiting" && !pending_detail.trim().is_empty() {
        locked
          .pending_details
          .insert(key.clone(), pending_detail.trim().to_string());
      }
      if next != "waiting" {
        locked.pending_details.remove(&key);
      }
      if next == prev {
        if next == "waiting" {
          let snap2 = Self::snapshot_from_locked(&locked);
          drop(locked);
          self.emit_snapshot(app, &snap2);
        }
        return;
      }
      locked.session_states.insert(key.clone(), next.to_string());
      let is_foreground = locked
        .active_slot
        .as_ref()
        .map(|slot| slot.committed && slot.account_key == key)
        .unwrap_or(false);
      let alias = locked
        .store
        .accounts
        .iter()
        .find(|a| a.provider_id == key.provider_id && a.uuid == key.uuid)
        .map(|a| a.alias.clone())
        .unwrap_or_default();
      let detail = locked
        .pending_details
        .get(&key)
        .cloned()
        .unwrap_or_default();
      let notice = if is_foreground {
        None
      } else if next == "waiting" {
        let body = if detail.is_empty() {
          "会话正在等待批准，可从托盘菜单或账号列表快速切过去处理。".to_string()
        } else {
          format!("待审批：{detail}")
        };
        Some((format!("「{alias}」需要你审批"), body))
      } else {
        None
      };
      let done_alias = if !is_foreground && next == "done" {
        Some(alias.clone())
      } else {
        None
      };
      (Self::snapshot_from_locked(&locked), notice, done_alias)
    };
    let (snap, notice, done_alias) = (snap_notice.0, snap_notice.1, snap_notice.2);
    self.emit_snapshot(app, &snap);
    if let Some((title, body)) = notice {
      Self::notify(app, &title, &body, Some(format!("account-{}", key.uuid)));
    }
    if let Some(alias) = done_alias {
      self.queue_done_note(app, alias).await;
    }
  }

  /// 通知分级：完成类不逐条打扰，先攒着——满 3 条或最久一条等满 45 分钟
  /// 合并成一条摘要；夜间 23:00–08:00 安静时段只攒不发，早上自动补发。
  /// 审批/过期/额度类仍走即时通知，不进这里。
  async fn queue_done_note(self: &Arc<Self>, app: &AppHandle, alias: String) {
    {
      let mut locked = self.inner.lock().await;
      if !locked.done_notes.iter().any(|(a, _)| a == &alias) {
        locked.done_notes.push((alias, now_ms()));
      }
    }
    self.flush_done_notes(app).await;
  }

  fn is_quiet_hours() -> bool {
    use chrono::Timelike;
    let h = chrono::Local::now().hour();
    h >= 23 || h < 8
  }

  async fn flush_done_notes(self: &Arc<Self>, app: &AppHandle) {
    let notes = {
      let mut locked = self.inner.lock().await;
      if locked.done_notes.is_empty() || Self::is_quiet_hours() {
        return;
      }
      let oldest = locked
        .done_notes
        .iter()
        .map(|(_, ts)| *ts)
        .min()
        .unwrap_or_else(now_ms);
      let due = locked.done_notes.len() >= 3
        || now_ms().saturating_sub(oldest) >= 45 * 60 * 1000;
      if !due {
        return;
      }
      std::mem::take(&mut locked.done_notes)
    };
    if notes.len() == 1 {
      Self::notify(
        app,
        &format!("「{}」的会话已完成", notes[0].0),
        "可以切过去查看结果了。",
        None,
      );
    } else {
      let names = notes
        .iter()
        .map(|(a, _)| a.as_str())
        .collect::<Vec<_>>()
        .join("、");
      Self::notify(
        app,
        "多个会话已完成",
        &format!("{names} 的会话已完成，可以切过去查看结果了。"),
        None,
      );
    }
  }

  /// 拖拽排序：按前端给出的顺序重新编号该 provider 的账号 sort_order 并落盘。
  /// 未出现在列表中的账号按现有相对顺序追加在末尾，避免丢号。
  pub async fn reorder_accounts(
    &self,
    raw_provider: &str,
    ordered_uuids: Vec<String>,
  ) -> Result<ManagerSnapshot, String> {
    let provider_id =
      ProviderId::parse(raw_provider).ok_or_else(|| "无效的服务标识".to_string())?;
    let mut locked = self.inner.lock().await;
    let mut order: Vec<String> = ordered_uuids;
    for acc in locked
      .store
      .accounts
      .iter()
      .filter(|a| a.provider_id == provider_id)
    {
      if !order.contains(&acc.uuid) {
        order.push(acc.uuid.clone());
      }
    }
    for (idx, uuid) in order.iter().enumerate() {
      if let Some(acc) = locked
        .store
        .accounts
        .iter_mut()
        .find(|a| a.provider_id == provider_id && &a.uuid == uuid)
      {
        acc.sort_order = (idx as i64) * 1024;
      }
    }
    save_store_atomic(&locked.store_path, &locked.store)?;
    Ok(Self::snapshot_from_locked(&locked))
  }

  /// 拉单个 GLaDOS 账号的状态（剩余天数 + 积分/连签）。
  async fn fetch_glados_status(&self, domain: &str, cookie: &str) -> GladosFetch {
    let proxy = self.effective_proxy_url().await;
    let mut builder = reqwest::Client::builder()
      .user_agent(GLADOS_UA)
      .connect_timeout(std::time::Duration::from_secs(10))
      .timeout(std::time::Duration::from_secs(15));
    if let Some(p) = &proxy {
      if let Ok(px) = reqwest::Proxy::all(p.as_str()) {
        builder = builder.proxy(px);
      }
    }
    let client = match builder.build() {
      Ok(c) => c,
      Err(e) => return GladosFetch::Failed(format!("网络客户端创建失败: {e}")),
    };
    let resp = client
      .get(format!("https://{domain}/api/user/status"))
      .header("Cookie", cookie)
      .header("Accept", "application/json")
      .send()
      .await;
    let resp = match resp {
      Ok(r) => r,
      Err(e) => return GladosFetch::Failed(format!("状态查询失败: {e}")),
    };
    let body = resp.text().await.unwrap_or_default();
    let value: serde_json::Value = match serde_json::from_str(&body) {
      Ok(v) => v,
      Err(_) => return GladosFetch::Failed("状态查询失败：响应格式异常".to_string()),
    };
    let code = value.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
    if code == -2 {
      return GladosFetch::Invalid;
    }
    if code != 0 {
      let msg = value
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("未知错误");
      return GladosFetch::Failed(format!("状态查询失败：{msg}"));
    }
    let data = value.get("data");
    let left_days = data
      .and_then(|d| d.get("leftDays"))
      .and_then(|v| v.as_f64())
      .unwrap_or(0.0);
    let email = ["email", "username", "name"]
      .iter()
      .filter_map(|k| data.and_then(|d| d.get(k)).and_then(|v| v.as_str()))
      .next()
      .unwrap_or("")
      .trim()
      .to_string();
    // 积分/连签是次要信息，拉不到不连累主状态。
    let (mut points, mut streak) = (None, None);
    if let Ok(r) = client
      .get(format!("https://{domain}/api/user/points"))
      .header("Cookie", cookie)
      .header("Accept", "application/json")
      .send()
      .await
    {
      if let Ok(text) = r.text().await {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
          if v.get("code").and_then(|c| c.as_i64()) == Some(0) {
            points = v
              .get("points")
              .and_then(|x| x.as_u64())
              .or_else(|| v.get("points").and_then(|x| x.as_f64()).map(|f| f as u64));
            streak = v.get("streak").and_then(|x| x.as_u64());
          }
        }
      }
    }
    GladosFetch::Ok(GladosStatus {
      email,
      left_days,
      points,
      streak,
    })
  }

  /// 批量同步 GLaDOS 账号状态：非强制时只拉 10 分钟未更新的账号。
  pub async fn sync_glados_status(self: &Arc<Self>, app: &AppHandle, force: bool) {
    let now = now_ms();
    let targets: Vec<(AccountKey, String, String)> = {
      let locked = self.inner.lock().await;
      locked
        .store
        .accounts
        .iter()
        .filter(|a| a.provider_id == ProviderId::glados() && !a.gd_cookie.is_empty())
        .filter(|a| {
          force
            || a.gd_synced_at_ms
              .map(|t| now.saturating_sub(t) > 600_000)
              .unwrap_or(true)
        })
        .map(|a| {
          (
            AccountKey {
              provider_id: a.provider_id.clone(),
              uuid: a.uuid.clone(),
            },
            a.gd_domain.clone(),
            a.gd_cookie.clone(),
          )
        })
        .collect()
    };
    if targets.is_empty() {
      return;
    }
    let mut results: Vec<(AccountKey, GladosFetch)> = Vec::new();
    for (key, domain, cookie) in &targets {
      let outcome = self.fetch_glados_status(domain, cookie).await;
      results.push((key.clone(), outcome));
    }
    let snap = {
      let mut locked = self.inner.lock().await;
      for (key, outcome) in &results {
        if let Some(acc) = locked
          .store
          .accounts
          .iter_mut()
          .find(|a| a.provider_id == key.provider_id && a.uuid == key.uuid)
        {
          acc.gd_synced_at_ms = Some(now_ms());
          match outcome {
            GladosFetch::Ok(st) => {
              acc.gd_left_days = Some(st.left_days);
              if st.points.is_some() {
                acc.gd_points = st.points;
              }
              if st.streak.is_some() {
                acc.gd_streak = st.streak;
              }
              acc.gd_error = String::new();
              acc.auth_state = AuthState::Authenticated;
            }
            GladosFetch::Invalid => {
              acc.gd_error = "Cookie 已失效".to_string();
              acc.auth_state = AuthState::LoggedOut;
            }
            GladosFetch::Failed(msg) => {
              acc.gd_error = msg.clone();
            }
          }
        }
      }
      let _ = save_store_atomic(&locked.store_path, &locked.store);
      Self::snapshot_from_locked(&locked)
    };
    self.emit_snapshot(app, &snap);
  }

  /// 添加 GLaDOS 账号：不走网页登录，保存整行 Cookie；添加前先调状态
  /// 接口验活（失效当场报错），别名取账号邮箱，到期/积分同步入库。
  pub async fn add_glados_account(
    self: &Arc<Self>,
    app: &AppHandle,
    raw_domain: &str,
    raw_cookie: &str,
  ) -> Result<ManagerSnapshot, String> {
    let cookie = raw_cookie.trim().to_string();
    if cookie.is_empty() {
      return Err("请粘贴 Cookie 整行".to_string());
    }
    if !glados_cookie_complete(&cookie) {
      return Err(
        "Cookie 不完整：需要包含 gld:sess 与 gld:sess.sig（或 koa:sess 与 koa:sess.sig），请从浏览器 F12 → Network 里整行复制"
          .to_string(),
      );
    }
    let Some(domain) = normalize_glados_domain(raw_domain) else {
      return Err("站点域名不在支持列表里（glados.cloud / glados.one / glados.rocks / glados-facility.com / railgun.info）".to_string());
    };
    let status = match self.fetch_glados_status(&domain, &cookie).await {
      GladosFetch::Ok(st) => st,
      GladosFetch::Invalid => {
        return Err(
          "Cookie 已失效或与该站点不匹配（服务器返回 code -2），请在该站点重新登录后整行复制"
            .to_string(),
        )
      }
      GladosFetch::Failed(m) => return Err(m),
    };
    let provider_id = ProviderId::glados();
    let (alias, auto_alias) = if status.email.is_empty() {
      ("GLaDOS 账号".to_string(), true)
    } else {
      (status.email.clone(), false)
    };
    let created_key = {
      let mut locked = self.inner.lock().await;
      if !locked.conflicts.is_empty() {
        return Err("请先处理 UUID 归属冲突后再新增账号".to_string());
      }
      if locked
        .store
        .accounts
        .iter()
        .any(|a| a.provider_id == provider_id && a.gd_cookie == cookie)
      {
        return Err("这个 Cookie 已经添加过了".to_string());
      }
      let uuid = loop {
        let candidate = Uuid::new_v4().hyphenated().to_string();
        let used_in_accounts = locked.store.accounts.iter().any(|a| a.uuid == candidate);
        let used_in_cleanup = locked.store.pending_cleanup.iter().any(|k| k.uuid == candidate);
        if !used_in_accounts && !used_in_cleanup {
          break candidate;
        }
      };
      let next_sort_order = locked
        .store
        .accounts
        .iter()
        .map(|a| a.sort_order)
        .max()
        .unwrap_or(-1024)
        + 1024;
      locked.store.accounts.push(AccountRecord {
        provider_id: provider_id.clone(),
        uuid: uuid.clone(),
        alias,
        created_at_ms: now_ms(),
        auto_alias,
        avatar_url: None,
        quota_text: None,
        quota_percent: None,
        quota_detail: None,
        auth_state: AuthState::Authenticated,
        quota_synced_at_ms: None,
        quota_stale: false,
        note: String::new(),
        session_state: "unknown".to_string(),
        pending_detail: String::new(),
        view_error: false,
        sort_order: next_sort_order,
        gd_cookie: cookie,
        gd_domain: domain,
        gd_left_days: Some(status.left_days),
        gd_points: status.points,
        gd_streak: status.streak,
        gd_synced_at_ms: Some(now_ms()),
        gd_error: String::new(),
        import_cookie: String::new(),
        page_error: false,
      });
      save_store_atomic(&locked.store_path, &locked.store)?;
      locked.selected_provider_id = provider_id.clone();
      AccountKey { provider_id, uuid }
    };
    self.switch_to(app, created_key, false).await
  }

  /// 更新 GLaDOS 账号的 Cookie（失效换新）：先验活再落盘，并让已有
  /// 视图立即种入新 Cookie 并刷新。
  pub async fn update_glados_cookie(
    self: &Arc<Self>,
    app: &AppHandle,
    raw_uuid: &str,
    raw_cookie: &str,
  ) -> Result<ManagerSnapshot, String> {
    let cookie = raw_cookie.trim().to_string();
    if cookie.is_empty() {
      return Err("请粘贴 Cookie 整行".to_string());
    }
    if !glados_cookie_complete(&cookie) {
      return Err(
        "Cookie 不完整：需要包含 gld:sess 与 gld:sess.sig（或 koa:sess 与 koa:sess.sig），请从浏览器 F12 → Network 里整行复制"
          .to_string(),
      );
    }
    let key = AccountKey {
      provider_id: ProviderId::glados(),
      uuid: raw_uuid.to_string(),
    };
    let domain = {
      let locked = self.inner.lock().await;
      locked
        .store
        .accounts
        .iter()
        .find(|a| a.provider_id == ProviderId::glados() && a.uuid == raw_uuid)
        .map(|a| a.gd_domain.clone())
        .ok_or_else(|| "账号不存在".to_string())?
    };
    let status = match self.fetch_glados_status(&domain, &cookie).await {
      GladosFetch::Ok(st) => st,
      GladosFetch::Invalid => {
        return Err(
          "Cookie 已失效或与该站点不匹配（服务器返回 code -2），请在该站点重新登录后整行复制"
            .to_string(),
        )
      }
      GladosFetch::Failed(m) => return Err(m),
    };
    let warm_label = {
      let mut locked = self.inner.lock().await;
      let Some(acc) = locked
        .store
        .accounts
        .iter_mut()
        .find(|a| a.provider_id == ProviderId::glados() && a.uuid == raw_uuid)
      else {
        return Err("账号不存在".to_string());
      };
      acc.gd_cookie = cookie.clone();
      acc.gd_left_days = Some(status.left_days);
      if status.points.is_some() {
        acc.gd_points = status.points;
      }
      if status.streak.is_some() {
        acc.gd_streak = status.streak;
      }
      acc.gd_synced_at_ms = Some(now_ms());
      acc.gd_error = String::new();
      acc.auth_state = AuthState::Authenticated;
      if acc.auto_alias && !status.email.is_empty() {
        acc.alias = status.email.clone();
        acc.auto_alias = false;
      }
      save_store_atomic(&locked.store_path, &locked.store)?;
      #[cfg(desktop)]
      {
        locked
          .warm_pool
          .get(&key)
          .map(|e| e.webview_label.clone())
      }
      #[cfg(not(desktop))]
      {
        Option::<String>::None
      }
    };
    if let Some(label) = warm_label {
      if let Some(wv) = app.get_webview(&label) {
        let _ = wv.eval(&glados_cookie_reset_script(&cookie, &domain));
      }
    }
    let snap = {
      let locked = self.inner.lock().await;
      Self::snapshot_from_locked(&locked)
    };
    self.emit_snapshot(app, &snap);
    Ok(snap)
  }

  /// 工具权限自动审批（开关默认关）：在出现审批卡的视图里点「允许一次」；
  /// 卡片文本命中高危关键词（删除/注销/退出登录/支付/改密等）时拦截不批。
  async fn maybe_auto_approve(
    self: &Arc<Self>,
    app: &AppHandle,
    webview: &tauri::Webview,
    key: &AccountKey,
  ) {
    let enabled = { self.inner.lock().await.store.auto_approve };
    if !enabled {
      return;
    }
    let Some(result) = Self::eval_string_result(webview, AUTO_APPROVE_JS).await else {
      return;
    };
    if result == "clicked" {
      let alias = {
        let locked = self.inner.lock().await;
        locked
          .store
          .accounts
          .iter()
          .find(|a| a.provider_id == key.provider_id && a.uuid == key.uuid)
          .map(|a| a.alias.clone())
          .unwrap_or_default()
      };
      Self::notify(
        app,
        &format!("「{alias}」已自动审批"),
        "自动审批点掉了这张权限卡（高危操作会被拦截）。不放心可在设置里关掉自动审批。",
        Some(format!("account-{}", key.uuid)),
      );
    }
  }

  async fn eval_string_result(webview: &tauri::Webview, js: &str) -> Option<String> {
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let tx_cell = Arc::new(std::sync::Mutex::new(Some(tx)));
    let tx_inner = Arc::clone(&tx_cell);
    webview
      .eval_with_callback(js, move |raw| {
        if let Some(sender) = tx_inner.lock().unwrap().take() {
          let _ = sender.send(raw);
        }
      })
      .ok()?;
    let raw = tokio::time::timeout(std::time::Duration::from_millis(1200), rx)
      .await
      .ok()?
      .ok()?;
    serde_json::from_str::<String>(&raw).ok()
  }

  pub async fn set_auto_approve(
    &self,
    enabled: bool,
  ) -> Result<ManagerSnapshot, String> {
    let mut locked = self.inner.lock().await;
    locked.store.auto_approve = enabled;
    save_store_atomic(&locked.store_path, &locked.store)?;
    Ok(Self::snapshot_from_locked(&locked))
  }

  // ---------- 多账号群聊协作 ----------

  fn groups_path(app_data_dir: &std::path::Path) -> PathBuf {
    app_data_dir.join("groups.json")
  }

  fn load_groups_file(app_data_dir: &std::path::Path) -> Vec<ChatGroupDef> {
    std::fs::read_to_string(Self::groups_path(app_data_dir))
      .ok()
      .and_then(|text| serde_json::from_str::<Vec<ChatGroupDef>>(&text).ok())
      .unwrap_or_default()
  }

  fn save_groups_locked(locked: &InnerState) {
    if let Ok(text) = serde_json::to_string_pretty(&locked.groups) {
      let _ = std::fs::write(Self::groups_path(&locked.app_data_dir), text);
    }
  }

  fn group_data_locked(locked: &InnerState) -> GroupData {
    GroupData {
      groups: locked
        .groups
        .iter()
        .map(|g| ChatGroupView {
          id: g.id.clone(),
          name: g.name.clone(),
          member_keys: g.member_keys.clone(),
          api_members: g
            .api_members
            .iter()
            .map(|m| ApiMemberView {
              id: m.id.clone(),
              name: m.name.clone(),
              base_url: m.base_url.clone(),
              model: m.model.clone(),
              has_key: !m.api_key.is_empty(),
            })
            .collect(),
          mode: g.mode.clone(),
          shared_context: g.shared_context.clone(),
          transcript: g.transcript.clone(),
        })
        .collect(),
      runs: locked.group_runs.clone(),
    }
  }

  pub async fn get_group_data(&self) -> GroupData {
    let locked = self.inner.lock().await;
    Self::group_data_locked(&locked)
  }

  pub async fn create_group(&self, name: String) -> Result<GroupData, String> {
    let name = name.trim().to_string();
    let mut locked = self.inner.lock().await;
    let name = if name.is_empty() {
      format!("群聊 {}", locked.groups.len() + 1)
    } else {
      name
    };
    locked.groups.push(ChatGroupDef {
      id: Uuid::new_v4().hyphenated().to_string(),
      name,
      member_keys: Vec::new(),
      api_members: Vec::new(),
      mode: "parallel".to_string(),
      shared_context: String::new(),
      transcript: Vec::new(),
    });
    Self::save_groups_locked(&locked);
    Ok(Self::group_data_locked(&locked))
  }

  pub async fn save_group(&self, input: GroupSaveInput) -> Result<GroupData, String> {
    let mut locked = self.inner.lock().await;
    let group = locked
      .groups
      .iter_mut()
      .find(|g| g.id == input.id)
      .ok_or_else(|| "群聊不存在".to_string())?;
    group.name = input.name.trim().to_string();
    group.mode = match input.mode.as_str() {
      "review" | "relay" => input.mode.clone(),
      _ => "parallel".to_string(),
    };
    group.shared_context = input.shared_context.clone();
    group.member_keys = input
      .member_keys
      .iter()
      .filter(|k| k.provider_id == ProviderId::muse())
      .cloned()
      .collect();
    let mut merged: Vec<ApiMemberDef> = Vec::new();
    for m in &input.api_members {
      let existing_key = if m.id.is_empty() {
        String::new()
      } else {
        group
          .api_members
          .iter()
          .find(|e| e.id == m.id)
          .map(|e| e.api_key.clone())
          .unwrap_or_default()
      };
      let key = match &m.api_key {
        Some(k) if !k.trim().is_empty() => k.trim().to_string(),
        _ => existing_key,
      };
      merged.push(ApiMemberDef {
        id: if m.id.is_empty() {
          Uuid::new_v4().hyphenated().to_string()
        } else {
          m.id.clone()
        },
        name: m.name.trim().to_string(),
        base_url: m.base_url.trim().trim_end_matches('/').to_string(),
        api_key: key,
        model: m.model.trim().to_string(),
      });
    }
    group.api_members = merged;
    Self::save_groups_locked(&locked);
    Ok(Self::group_data_locked(&locked))
  }

  pub async fn delete_group(&self, group_id: String) -> Result<GroupData, String> {
    let mut locked = self.inner.lock().await;
    locked.groups.retain(|g| g.id != group_id);
    locked.group_runs.remove(&group_id);
    Self::save_groups_locked(&locked);
    Ok(Self::group_data_locked(&locked))
  }

  async fn group_append_msg(&self, group_id: &str, author: &str, role: &str, text: &str) {
    let mut locked = self.inner.lock().await;
    if let Some(g) = locked.groups.iter_mut().find(|g| g.id == group_id) {
      g.transcript.push(GroupMsg {
        author: author.to_string(),
        role: role.to_string(),
        text: text.to_string(),
        ts_ms: now_ms(),
      });
      if g.transcript.len() > 500 {
        let overflow = g.transcript.len() - 500;
        g.transcript.drain(0..overflow);
      }
      Self::save_groups_locked(&locked);
    }
  }

  async fn group_set_phase(&self, group_id: &str, phase: Option<String>) {
    let mut locked = self.inner.lock().await;
    match phase {
      Some(p) => {
        locked.group_runs.insert(group_id.to_string(), p);
      }
      None => {
        locked.group_runs.remove(group_id);
      }
    }
  }

  /// 发起一轮群聊：立即返回，后台按模式驱动各成员作答，前端轮询进度。
  pub async fn send_group_message(
    self: &Arc<Self>,
    app: &AppHandle,
    group_id: String,
    text: String,
  ) -> Result<GroupData, String> {
    let text = text.trim().to_string();
    if text.is_empty() {
      return Err("消息不能为空".to_string());
    }
    {
      let mut locked = self.inner.lock().await;
      if locked.group_runs.contains_key(&group_id) {
        return Err("这个群聊正在进行上一轮，等它结束再发".to_string());
      }
      if !locked.groups.iter().any(|g| g.id == group_id) {
        return Err("群聊不存在".to_string());
      }
      locked
        .group_runs
        .insert(group_id.clone(), "准备中…".to_string());
    }
    let mgr = Arc::clone(self);
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
      mgr.run_group_round(&app2, &group_id, &text).await;
    });
    Ok(self.get_group_data().await)
  }

  async fn run_group_round(self: &Arc<Self>, app: &AppHandle, group_id: &str, raw_text: &str) {
    let group = {
      let locked = self.inner.lock().await;
      locked.groups.iter().find(|g| g.id == group_id).cloned()
    };
    let Some(group) = group else {
      self.group_set_phase(group_id, None).await;
      return;
    };
    // 解析 @点名：命中成员名/别名 → 只问被点名者；@全体 或无点名 → 全部成员。
    let aliases: HashMap<AccountKey, String> = {
      let locked = self.inner.lock().await;
      locked
        .store
        .accounts
        .iter()
        .map(|a| {
          (
            AccountKey {
              provider_id: a.provider_id.clone(),
              uuid: a.uuid.clone(),
            },
            a.alias.clone(),
          )
        })
        .collect()
    };
    #[derive(Clone)]
    enum Target {
      Muse(AccountKey, String),
      Api(ApiMemberDef),
    }
    let mut all_targets: Vec<Target> = Vec::new();
    for k in &group.member_keys {
      if let Some(alias) = aliases.get(k) {
        all_targets.push(Target::Muse(k.clone(), alias.clone()));
      }
    }
    for m in &group.api_members {
      if !m.name.trim().is_empty() {
        all_targets.push(Target::Api(m.clone()));
      }
    }
    let mentioned_all = raw_text.contains("@全体") || raw_text.to_lowercase().contains("@all");
    let mut targets: Vec<Target> = Vec::new();
    if !mentioned_all {
      for t in &all_targets {
        let name = match t {
          Target::Muse(_, alias) => alias.as_str(),
          Target::Api(m) => m.name.as_str(),
        };
        if !name.is_empty() && raw_text.contains(&format!("@{name}")) {
          targets.push(t.clone());
        }
      }
    }
    if targets.is_empty() {
      targets = all_targets.clone();
    }
    if targets.is_empty() {
      self
        .group_append_msg(group_id, "系统", "system", "这个群聊还没有成员，先在左侧设置里添加 Muse 账号或 API 成员。")
        .await;
      self.group_set_phase(group_id, None).await;
      return;
    }
    self.group_append_msg(group_id, "我", "user", raw_text).await;
    let ctx = group.shared_context.trim().to_string();
    let with_ctx = |body: String| -> String {
      if ctx.is_empty() {
        body
      } else {
        format!("【共享上下文】{ctx}\n\n{body}")
      }
    };
    let ask = |target: Target, prompt: String| {
      let mgr = Arc::clone(self);
      let app = app.clone();
      async move {
        match &target {
          Target::Muse(key, _) => {
            #[cfg(desktop)]
            {
              mgr.ask_muse_member(&app, key, &prompt).await
            }
            #[cfg(not(desktop))]
            {
              let _ = key;
              Err("群聊中的 Muse 账号成员目前仅桌面端可用".to_string())
            }
          }
          Target::Api(m) => Self::ask_api_member(m, &prompt).await,
        }
      }
    };
    let target_name = |t: &Target| -> String {
      match t {
        Target::Muse(_, alias) => alias.clone(),
        Target::Api(m) => m.name.clone(),
      }
    };
    match group.mode.as_str() {
      "review" => {
        let mut prior: Vec<(String, String)> = Vec::new();
        for (i, t) in targets.iter().enumerate() {
          let name = target_name(t);
          self
            .group_set_phase(group_id, Some(format!("等待「{name}」{}…", if i == 0 { "作答" } else { "评审" })))
            .await;
          let prompt = if i == 0 {
            with_ctx(raw_text.to_string())
          } else {
            let mut p = format!("原始问题：{raw_text}\n\n");
            for (a, r) in &prior {
              p.push_str(&format!("【{a} 的回答】\n{r}\n\n"));
            }
            p.push_str("请评审上面的回答：指出问题与不足，给出改进意见或更好的答案。");
            with_ctx(p)
          };
          match ask(t.clone(), prompt).await {
            Ok(reply) => {
              self.group_append_msg(group_id, &name, "member", &reply).await;
              prior.push((name, reply));
            }
            Err(e) => {
              self
                .group_append_msg(group_id, "系统", "system", &format!("「{name}」未能作答：{e}"))
                .await;
            }
          }
        }
      }
      "relay" => {
        let mut prev: Option<(String, String)> = None;
        for t in targets.iter() {
          let name = target_name(t);
          self
            .group_set_phase(group_id, Some(format!("等待「{name}」接力…")))
            .await;
          let prompt = match &prev {
            None => with_ctx(raw_text.to_string()),
            Some((pa, pr)) => with_ctx(format!(
              "原始需求：{raw_text}\n\n【上一位成员「{pa}」的输出】\n{pr}\n\n请在此基础上接力：承接它的结果继续完善、推进或补足，最终给出你的完整版本。"
            )),
          };
          match ask(t.clone(), prompt).await {
            Ok(reply) => {
              self.group_append_msg(group_id, &name, "member", &reply).await;
              prev = Some((name, reply));
            }
            Err(e) => {
              self
                .group_append_msg(group_id, "系统", "system", &format!("「{name}」未能作答：{e}"))
                .await;
            }
          }
        }
      }
      _ => {
        // parallel：逐个独立作答（互不可见），结果依次呈现。
        for t in targets.iter() {
          let name = target_name(t);
          self
            .group_set_phase(group_id, Some(format!("等待「{name}」作答…")))
            .await;
          match ask(t.clone(), with_ctx(raw_text.to_string())).await {
            Ok(reply) => {
              self.group_append_msg(group_id, &name, "member", &reply).await;
            }
            Err(e) => {
              self
                .group_append_msg(group_id, "系统", "system", &format!("「{name}」未能作答：{e}"))
                .await;
            }
          }
        }
      }
    }
    self.group_set_phase(group_id, None).await;
  }

  /// 取得成员账号可驱动的视图：已有暖/前台视图直接用，否则预热拉起后等待就绪。
  #[cfg(desktop)]
  async fn group_member_webview(
    self: &Arc<Self>,
    app: &AppHandle,
    key: &AccountKey,
  ) -> Result<tauri::Webview, String> {
    let existing = {
      let locked = self.inner.lock().await;
      locked
        .warm_pool
        .get(key)
        .map(|e| e.webview_label.clone())
    };
    if let Some(label) = existing {
      if let Some(wv) = app.get_webview(&label) {
        return Ok(wv);
      }
    }
    let account = {
      let locked = self.inner.lock().await;
      locked
        .store
        .accounts
        .iter()
        .find(|a| a.provider_id == key.provider_id && a.uuid == key.uuid)
        .cloned()
        .ok_or_else(|| "成员账号不存在".to_string())?
    };
    self.prewarm_desktop_account(app, account).await?;
    for _ in 0..40 {
      let label = {
        let locked = self.inner.lock().await;
        locked.warm_pool.get(key).map(|e| e.webview_label.clone())
      };
      if let Some(label) = label {
        if let Some(wv) = app.get_webview(&label) {
          return Ok(wv);
        }
      }
      tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    Err("成员视图启动超时".to_string())
  }

  /// 驱动一个 Muse 成员：在其视图里新开对话、发问、等回复完成并提取文本。
  #[cfg(desktop)]
  async fn ask_muse_member(
    self: &Arc<Self>,
    app: &AppHandle,
    key: &AccountKey,
    prompt: &str,
  ) -> Result<String, String> {
    let wv = self.group_member_webview(app, key).await?;
    let entry = get_provider(&key.provider_id).info.entry_url;
    let entry_url = Url::parse(&entry).map_err(|_| "入口地址无效".to_string())?;
    let _ = wv.navigate(entry_url);
    // 等输入框出现
    let mut ready = false;
    for _ in 0..40 {
      tokio::time::sleep(std::time::Duration::from_millis(700)).await;
      if let Some(r) = Self::eval_string_result(&wv, GROUP_COMPOSER_CHECK_JS).await {
        if r == "yes" {
          ready = true;
          break;
        }
      }
    }
    if !ready {
      if let Some(probe) = Self::eval_identity_probe(&wv).await {
        if probe.logged_out {
          return Err("该账号未登录".to_string());
        }
      }
      return Err("页面未就绪（没找到输入框）".to_string());
    }
    let send_js = GROUP_SEND_JS.replace(
      "__PROMPT_JSON__",
      &serde_json::to_string(prompt).unwrap_or_else(|_| "\"\"".to_string()),
    );
    let sent = Self::eval_string_result(&wv, &send_js).await;
    if sent.as_deref() != Some("sent") {
      return Err("发送失败（没找到发送按钮）".to_string());
    }
    // 轮询回复：文本稳定且不在生成中即完成
    let head: String = prompt.chars().take(30).collect();
    let poll_js = GROUP_POLL_JS.replace(
      "__HEAD_JSON__",
      &serde_json::to_string(&head).unwrap_or_else(|_| "\"\"".to_string()),
    );
    let mut last_text = String::new();
    let mut stable = 0u32;
    for _ in 0..80 {
      tokio::time::sleep(std::time::Duration::from_millis(3000)).await;
      let Some(raw) = Self::eval_string_result(&wv, &poll_js).await else {
        continue;
      };
      let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        continue;
      };
      let working = v.get("working").and_then(|x| x.as_bool()).unwrap_or(false);
      let text = v
        .get("text")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
      if !working && !text.is_empty() && text == last_text {
        stable += 1;
        if stable >= 2 {
          return Ok(text);
        }
      } else {
        stable = 0;
      }
      if !text.is_empty() {
        last_text = text;
      }
    }
    if !last_text.is_empty() {
      return Ok(last_text);
    }
    Err("等待回复超时".to_string())
  }

  /// 外部 API 成员：OpenAI 兼容 chat/completions。
  async fn ask_api_member(member: &ApiMemberDef, prompt: &str) -> Result<String, String> {
    if member.base_url.is_empty() || member.model.is_empty() {
      return Err("API 成员未配置接口地址或模型".to_string());
    }
    let url = format!("{}/chat/completions", member.base_url);
    let body = serde_json::json!({
      "model": member.model,
      "messages": [
        { "role": "user", "content": prompt }
      ]
    });
    let client = reqwest::Client::builder()
      .timeout(std::time::Duration::from_secs(120))
      .build()
      .map_err(|e| e.to_string())?;
    let mut req = client
      .post(&url)
      .header("Content-Type", "application/json")
      .body(serde_json::to_string(&body).map_err(|e| e.to_string())?);
    if !member.api_key.is_empty() {
      req = req.header("Authorization", format!("Bearer {}", member.api_key));
    }
    let resp = req.send().await.map_err(|e| format!("请求失败：{e}"))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
      return Err(format!("接口返回 {status}：{}", text.chars().take(160).collect::<String>()));
    }
    let v: serde_json::Value = serde_json::from_str(&text).map_err(|_| "接口响应不是 JSON".to_string())?;
    let content = v
      .get("choices")
      .and_then(|c| c.get(0))
      .and_then(|c| c.get("message"))
      .and_then(|m| m.get("content"))
      .and_then(|c| c.as_str())
      .unwrap_or("")
      .trim()
      .to_string();
    if content.is_empty() {
      return Err("接口没有返回内容".to_string());
    }
    Ok(content)
  }

  /// 记录页面异常状态（探针检出错误页/受限页）：集合变化时才发快照。
  async fn apply_page_error(self: &Arc<Self>, app: &AppHandle, key: &AccountKey, is_error: bool) {
    let snap = {
      let mut locked = self.inner.lock().await;
      let changed = if is_error {
        locked.page_errors.insert(key.clone())
      } else {
        locked.page_errors.remove(key)
      };
      if !changed {
        return;
      }
      Self::snapshot_from_locked(&locked)
    };
    self.emit_snapshot(app, &snap);
  }

  /// 清理重登：关掉该账号所有视图、删除其隔离数据存储（登录态全清），
  /// 置为已退出并重新打开到登录入口。账号本身与备注保留。
  pub async fn reset_account_session(
    self: &Arc<Self>,
    app: &AppHandle,
    raw_provider: &str,
    raw_uuid: &str,
  ) -> Result<ManagerSnapshot, String> {
    let provider_id = ProviderId::parse(raw_provider).ok_or_else(|| "无效的服务标识".to_string())?;
    let uuid = normalize_uuid(raw_uuid).ok_or_else(|| "无效的账号 UUID".to_string())?;
    let key = AccountKey {
      provider_id: provider_id.clone(),
      uuid: uuid.clone(),
    };
    {
      let mut locked = self.inner.lock().await;
      if !locked
        .store
        .accounts
        .iter()
        .any(|a| a.provider_id == provider_id && a.uuid == uuid)
      {
        return Err("未找到该账号".to_string());
      }
      let active_matches = locked
        .active_slot
        .as_ref()
        .map(|s| s.account_key == key)
        .unwrap_or(false);
      if active_matches {
        let next_seq = self.current_seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.hide_foreground_slot(app, next_seq, &mut locked).await;
      }
      #[cfg(desktop)]
      {
        locked.prewarm_failed.remove(&key);
        if let Some(warm_entry) = locked.warm_pool.remove(&key) {
          Self::close_warm_entry(app, warm_entry);
          Self::apply_desktop_layout_locked(app, &locked);
        }
      }
      if let Some(acc) = locked
        .store
        .accounts
        .iter_mut()
        .find(|a| a.provider_id == provider_id && a.uuid == uuid)
      {
        acc.auth_state = AuthState::LoggedOut;
        acc.session_state = "unknown".to_string();
        acc.pending_detail = String::new();
        acc.view_error = false;
      }
      locked.session_states.remove(&key);
      locked.pending_details.remove(&key);
      locked.page_errors.remove(&key);
      save_store_atomic(&locked.store_path, &locked.store)?;
    }
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    let _ = self.delete_profile_for_key(app, &uuid).await;
    self.switch_to(app, key, false).await
  }

  pub async fn remove_account(
    &self,
    app: &AppHandle,
    raw_provider: &str,
    raw_uuid: &str,
  ) -> Result<ManagerSnapshot, String> {
    let provider_id = ProviderId::parse(raw_provider).ok_or_else(|| "无效的服务标识".to_string())?;
    let uuid = normalize_uuid(raw_uuid).ok_or_else(|| "无效的账号 UUID".to_string())?;
    let key = AccountKey {
      provider_id: provider_id.clone(),
      uuid: uuid.clone(),
    };

    let closed_desktop_view = {
      let mut locked = self.inner.lock().await;
      if !locked.conflicts.is_empty() {
        return Err("存在 UUID 归属冲突，请先完成归属裁决".to_string());
      }
      let idx = locked
        .store
        .accounts
        .iter()
        .position(|a| a.provider_id == provider_id && a.uuid == uuid)
        .ok_or_else(|| "账号归属核对失败，未找到该账号".to_string())?;

      locked.store.accounts.remove(idx);
      if locked.store.last_committed.as_ref() == Some(&key) {
        locked.store.last_committed = None;
      }
      if locked.last_active_per_provider.get(&provider_id) == Some(&key) {
        locked.last_active_per_provider.remove(&provider_id);
      }
      if !locked.store.pending_cleanup.contains(&key) {
        locked.store.pending_cleanup.push(key.clone());
      }
      save_store_atomic(&locked.store_path, &locked.store)?;

      let active_matches = locked
        .active_slot
        .as_ref()
        .map(|s| s.account_key == key)
        .unwrap_or(false);
      if active_matches {
        let next_seq = self.current_seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.hide_foreground_slot(app, next_seq, &mut locked).await;
      }

      #[cfg(desktop)]
      {
        locked.prewarm_failed.remove(&key);
        if let Some(warm_entry) = locked.warm_pool.remove(&key) {
          Self::close_warm_entry(app, warm_entry);
          Self::apply_desktop_layout_locked(app, &locked);
          true
        } else {
          false
        }
      }
      #[cfg(not(desktop))]
      {
        false
      }
    };

    if closed_desktop_view {
      tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    }

    if self.delete_profile_for_key(app, &uuid).await.is_ok() {
      let mut locked = self.inner.lock().await;
      locked.store.pending_cleanup.retain(|k| k != &key);
      let _ = save_store_atomic(&locked.store_path, &locked.store);
    }

    Ok(self.get_snapshot().await)
  }

  pub async fn set_modal_active(
    &self,
    app: &AppHandle,
    active: bool,
  ) -> Result<ManagerSnapshot, String> {
    let mut locked = self.inner.lock().await;
    locked.modal_active = active;
    #[cfg(desktop)]
    Self::apply_desktop_layout_locked(app, &locked);
    Ok(Self::snapshot_from_locked(&locked))
  }

  pub async fn open_official_site(
    &self,
    app: &AppHandle,
    raw_provider: &str,
  ) -> Result<ManagerSnapshot, String> {
    let provider_id = ProviderId::parse(raw_provider).ok_or_else(|| "无效的服务标识".to_string())?;
    let homepage = get_provider(&provider_id).info.homepage_url;
    let _ = app;
    platform::open_external_browser(&homepage)?;
    Ok(self.get_snapshot().await)
  }

  pub async fn resolve_uuid_conflict(
    &self,
    keep_provider_raw: &str,
    raw_uuid: &str,
  ) -> Result<ManagerSnapshot, String> {
    let keep_provider =
      ProviderId::parse(keep_provider_raw).ok_or_else(|| "无效的服务标识".to_string())?;
    let uuid = normalize_uuid(raw_uuid).ok_or_else(|| "无效的账号 UUID".to_string())?;

    let mut locked = self.inner.lock().await;
    let mut kept_first = false;
    for acc in &mut locked.store.accounts {
      if acc.uuid == uuid {
        if acc.provider_id == keep_provider && !kept_first {
          kept_first = true;
        } else {
          acc.uuid = Uuid::new_v4().hyphenated().to_string();
        }
      }
    }
    locked.conflicts = detect_conflicts(&locked.store.accounts);
    if locked.conflicts.is_empty() {
      locked.notice = None;
    }
    save_store_atomic(&locked.store_path, &locked.store)?;
    Ok(Self::snapshot_from_locked(&locked))
  }

  pub async fn dismiss_notice(&self) -> ManagerSnapshot {
    let mut locked = self.inner.lock().await;
    locked.notice = None;
    Self::snapshot_from_locked(&locked)
  }

  /// 当前生效的代理 URL：开启「跟随系统」时读 macOS 系统代理，否则用手动设置。
  async fn effective_proxy_url(&self) -> Option<Url> {
    let (follow, manual) = {
      let locked = self.inner.lock().await;
      (
        locked.store.proxy_follow_system,
        locked.store.proxy_url.clone(),
      )
    };
    if follow {
      if let Some(sys) = Self::system_proxy_cached() {
        if let Ok(url) = Url::parse(&sys) {
          return Some(url);
        }
      }
    }
    manual.as_deref().and_then(|s| Url::parse(s).ok())
  }

  /// 系统代理解析结果缓存 30 秒，避免每次建视图都跑 scutil。
  fn system_proxy_cached() -> Option<String> {
    use std::sync::Mutex as StdMutex;
    static CACHE: StdMutex<Option<(std::time::Instant, Option<String>)>> =
      StdMutex::new(None);
    let mut guard = CACHE.lock().ok()?;
    if let Some((at, val)) = &*guard {
      if at.elapsed() < std::time::Duration::from_secs(30) {
        return val.clone();
      }
    }
    let fresh = platform::resolve_system_proxy();
    *guard = Some((std::time::Instant::now(), fresh.clone()));
    fresh
  }

  /// 保存代理设置（仅 macOS）。代理在账号视图创建时生效，因此保存后
  /// 关闭全部已打开的账号视图，下次打开账号时按新代理重新创建。
  #[cfg(not(desktop))]
  pub async fn set_proxy_url(
    self: &Arc<Self>,
    _app: &AppHandle,
    _raw_proxy_url: &str,
  ) -> Result<ManagerSnapshot, String> {
    Err("移动端暂不支持代理设置".to_string())
  }

  #[cfg(desktop)]
  pub async fn set_proxy_url(
    self: &Arc<Self>,
    app: &AppHandle,
    raw_proxy_url: &str,
  ) -> Result<ManagerSnapshot, String> {
    {
      let normalized = normalize_proxy_url(raw_proxy_url)?;
      let next_seq = self.current_seq.fetch_add(1, Ordering::SeqCst) + 1;
      let mut locked = self.inner.lock().await;
      if locked.store.proxy_url == normalized {
        return Ok(Self::snapshot_from_locked(&locked));
      }
      let previous = locked.store.proxy_url.clone();
      locked.store.proxy_url = normalized.clone();
      if let Err(err) = save_store_atomic(&locked.store_path, &locked.store) {
        locked.store.proxy_url = previous;
        return Err(err);
      }

      // 关闭全部已预热/打开的账号视图，确保旧代理的视图不被复用。
      self.hide_foreground_slot(app, next_seq, &mut locked).await;
      #[cfg(desktop)]
      {
        let entries: Vec<WarmDesktopEntry> = locked.warm_pool.drain().map(|(_, e)| e).collect();
        for entry in entries {
          Self::close_warm_entry(app, entry);
        }
        locked.prewarm_failed.clear();
        Self::apply_desktop_layout_locked(app, &locked);
      }

      locked.notice = Some(match &normalized {
        Some(url) => format!("代理已设置为 {url}，重新打开账号后生效"),
        None => "代理已关闭，重新打开账号后生效".to_string(),
      });
      let snap = Self::snapshot_from_locked(&locked);
      drop(locked);
      self.emit_snapshot(app, &snap);
      Ok(snap)
    }
  }

  /// 开关「跟随系统代理」。与手动代理一样，切换后关闭全部已打开视图，
  /// 重新打开账号时按新的生效代理创建。
  #[cfg(not(desktop))]
  pub async fn set_proxy_follow_system(
    self: &Arc<Self>,
    _app: &AppHandle,
    _follow: bool,
  ) -> Result<ManagerSnapshot, String> {
    Err("移动端暂不支持代理设置".to_string())
  }

  #[cfg(desktop)]
  pub async fn set_proxy_follow_system(
    self: &Arc<Self>,
    app: &AppHandle,
    enabled: bool,
  ) -> Result<ManagerSnapshot, String> {
    let next_seq = self.current_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let mut locked = self.inner.lock().await;
    if locked.store.proxy_follow_system == enabled {
      return Ok(Self::snapshot_from_locked(&locked));
    }
    let previous = locked.store.proxy_follow_system;
    locked.store.proxy_follow_system = enabled;
    if let Err(err) = save_store_atomic(&locked.store_path, &locked.store) {
      locked.store.proxy_follow_system = previous;
      return Err(err);
    }

    self.hide_foreground_slot(app, next_seq, &mut locked).await;
    #[cfg(desktop)]
    {
      let entries: Vec<WarmDesktopEntry> = locked.warm_pool.drain().map(|(_, e)| e).collect();
      for entry in entries {
        Self::close_warm_entry(app, entry);
      }
      locked.prewarm_failed.clear();
      Self::apply_desktop_layout_locked(app, &locked);
    }

    locked.notice = Some(if enabled {
      match Self::system_proxy_cached() {
        Some(sys) => format!("已跟随系统代理（当前系统代理：{sys}），重新打开账号后生效"),
        None => "已跟随系统代理，但系统当前未启用代理，将直连；重新打开账号后生效".to_string(),
      }
    } else {
      "已关闭跟随系统代理，重新打开账号后生效".to_string()
    });
    let snap = Self::snapshot_from_locked(&locked);
    drop(locked);
    self.emit_snapshot(app, &snap);
    Ok(snap)
  }

  /// 批量导出全部账号：逐个读各账号 WK 数据仓的 Cookie（GLaDOS 用已存的
  /// Cookie 串），连同别名 / 备注 / 自定义服务定义打成 JSON 写入下载目录，
  /// JSON 全文一并返回（前端可复制，走通用剪贴板传到手机）。
  /// 注意：导出文件等于全套登录凭证，调用方需提示用户妥善保管。
  pub async fn export_accounts_data(
    &self,
    app: &AppHandle,
  ) -> Result<AccountsExportResult, String> {
    use tauri::Manager as _;
    let (accounts, custom_sites) = {
      let locked = self.inner.lock().await;
      (locked.store.accounts.clone(), locked.custom_sites.clone())
    };
    let mut out_accounts: Vec<serde_json::Value> = Vec::new();
    let mut cookie_count = 0usize;
    let mut failed: Vec<String> = Vec::new();
    for acc in &accounts {
      let cookies = if acc.provider_id == ProviderId::glados() {
        Vec::new()
      } else {
        match crate::platform::read_store_cookies(app, &acc.uuid).await {
          Ok(list) => list,
          Err(e) => {
            failed.push(format!("{}：{}", acc.alias, e));
            Vec::new()
          }
        }
      };
      cookie_count += cookies.len();
      out_accounts.push(serde_json::json!({
        "providerId": acc.provider_id.as_str(),
        "alias": acc.alias,
        "note": acc.note,
        "gdDomain": acc.gd_domain,
        "gdCookie": acc.gd_cookie,
        "cookies": cookies,
      }));
    }
    let payload = serde_json::json!({
      "app": "multi-agent-account-manager",
      "kind": "accounts-export",
      "version": 1,
      "exportedAt": chrono::Utc::now().to_rfc3339(),
      "customSites": custom_sites,
      "accounts": out_accounts,
    });
    let json = serde_json::to_string_pretty(&payload)
      .map_err(|e| format!("序列化导出数据失败: {e}"))?;
    // 写文件只是桌面端的便利（隔空投送发文件）：尽力而为，写不成
    // 也不要把整单导出拖失败——JSON 内容本身才是正主，复制就能走。
    // iOS 没有「下载目录」概念，旧实现在这一步必挂且连带复制路径
    // 一起死，手机上等于没法导出。
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let path = app
      .path()
      .download_dir()
      .ok()
      .and_then(|dir| {
        let p = dir.join(format!("maam-accounts-export-{stamp}.json"));
        std::fs::write(&p, &json)
          .ok()
          .map(|_| p.to_string_lossy().to_string())
      })
      .unwrap_or_default();
    Ok(AccountsExportResult {
      path,
      json,
      account_count: accounts.len(),
      cookie_count,
      failed,
    })
  }

  /// 批量导入导出 JSON：先补齐自定义服务定义，再逐个建号并把 Cookie
  /// 原生种入新账号的数据仓（含 HttpOnly）。同服务同别名已存在则跳过。
  pub async fn import_accounts_data(
    self: &Arc<Self>,
    app: &AppHandle,
    raw_json: &str,
  ) -> Result<ManagerSnapshot, String> {
    let file: AccountsImportFile = serde_json::from_str(raw_json.trim())
      .map_err(|e| format!("导入内容解析失败（需要叠号的导出 JSON）: {e}"))?;
    if file.accounts.is_empty() {
      return Err("导入内容里没有账号".to_string());
    }
    {
      let mut locked = self.inner.lock().await;
      let mut changed = false;
      for def in &file.custom_sites {
        if !locked.custom_sites.iter().any(|d| d.id == def.id) {
          locked.custom_sites.push(def.clone());
          changed = true;
        }
      }
      if changed {
        self.reregister_custom_sites(&locked);
        self.save_custom_sites_file(&locked);
      }
    }

    let mut created = 0usize;
    let mut skipped = 0usize;
    let mut failed: Vec<String> = Vec::new();
    let mut last_created: Option<AccountKey> = None;
    for entry in &file.accounts {
      let Some(provider_id) = ProviderId::parse(&entry.provider_id) else {
        failed.push(format!("{}：未知服务 {}", entry.alias, entry.provider_id));
        continue;
      };
      let exists = {
        let locked = self.inner.lock().await;
        !entry.alias.is_empty()
          && locked
            .store
            .accounts
            .iter()
            .any(|a| a.provider_id == provider_id && a.alias == entry.alias)
      };
      if exists {
        skipped += 1;
        continue;
      }
      let before: HashSet<String> = {
        let locked = self.inner.lock().await;
        locked.store.accounts.iter().map(|a| a.uuid.clone()).collect()
      };
      let add_result = if provider_id == ProviderId::glados() {
        self
          .add_glados_account(app, &entry.gd_domain, &entry.gd_cookie)
          .await
          .map(|_| ())
      } else {
        self
          .add_account(app, &entry.provider_id, &entry.alias, "")
          .await
          .map(|_| ())
      };
      if let Err(e) = add_result {
        failed.push(format!("{}：{}", entry.alias, e));
        continue;
      }
      let new_key = {
        let locked = self.inner.lock().await;
        locked
          .store
          .accounts
          .iter()
          .find(|a| !before.contains(&a.uuid))
          .map(|a| AccountKey {
            provider_id: a.provider_id.clone(),
            uuid: a.uuid.clone(),
          })
      };
      let Some(new_key) = new_key else {
        failed.push(format!("{}：建号后未找到新账号", entry.alias));
        continue;
      };
      created += 1;
      last_created = Some(new_key.clone());
      if !entry.note.is_empty() {
        let _ = self
          .set_account_note(new_key.provider_id.as_str(), &new_key.uuid, &entry.note)
          .await;
      }
      if provider_id != ProviderId::glados() && !entry.cookies.is_empty() {
        match crate::platform::seed_store_cookies(app, &new_key.uuid, &entry.cookies).await {
          Ok(_) => {}
          Err(e) => failed.push(format!("{}：Cookie 种入失败（{}）", entry.alias, e)),
        }
      }
    }

    // 移动端逐个建号会依次打开账号窗口，导入完关掉最后一个，回到列表。
    #[cfg(not(desktop))]
    if let Some(key) = &last_created {
      self.mobile_close_account_view(app, key).await;
    }

    let mut snap = self.get_snapshot().await;
    let mut notice = format!("批量导入完成：新建 {created} 个");
    if skipped > 0 {
      notice += &format!("，跳过 {skipped} 个已存在");
    }
    if !failed.is_empty() {
      notice += &format!("，失败 {} 个：{}", failed.len(), failed.join("；"));
    }
    snap.notice = Some(notice);
    self.emit_snapshot(app, &snap);
    Ok(snap)
  }

  pub async fn switch_account(
    self: &Arc<Self>,
    app: &AppHandle,
    raw_provider: &str,
    raw_uuid: &str,
  ) -> Result<ManagerSnapshot, String> {
    let provider_id = ProviderId::parse(raw_provider).ok_or_else(|| "无效的服务标识".to_string())?;
    let uuid = normalize_uuid(raw_uuid).ok_or_else(|| "无效的账号 UUID".to_string())?;
    let key = AccountKey { provider_id, uuid };
    self.switch_to(app, key, false).await
  }

  /// 托盘点击只带 uuid：先查账号所属服务，再走统一切换入口。
  pub async fn switch_account_by_uuid(
    self: &Arc<Self>,
    app: &AppHandle,
    raw_uuid: &str,
  ) -> Result<ManagerSnapshot, String> {
    let uuid = normalize_uuid(raw_uuid).ok_or_else(|| "无效的账号 UUID".to_string())?;
    let provider_id = {
      let locked = self.inner.lock().await;
      locked
        .store
        .accounts
        .iter()
        .find(|a| a.uuid == uuid)
        .map(|a| a.provider_id.clone())
    };
    let Some(provider_id) = provider_id else {
      return Ok(self.get_snapshot().await);
    };
    let key = AccountKey { provider_id, uuid };
    self.switch_to(app, key, false).await
  }

  pub async fn switch_account_by_index(
    self: &Arc<Self>,
    app: &AppHandle,
    index_1_based: u8,
  ) -> Result<ManagerSnapshot, String> {
    if index_1_based == 0 {
      return Ok(self.get_snapshot().await);
    }
    let (provider_id, target_uuid) = {
      let locked = self.inner.lock().await;
      let pid = locked.selected_provider_id.clone();
      let accounts: Vec<_> = locked
        .store
        .accounts
        .iter()
        .filter(|a| a.provider_id == pid)
        .collect();
      let idx = (index_1_based - 1) as usize;
      if let Some(acc) = accounts.get(idx) {
        (pid, acc.uuid.clone())
      } else {
        return Ok(Self::snapshot_from_locked(&locked));
      }
    };
    self.switch_account(app, provider_id.as_str(), &target_uuid).await
  }

  pub async fn trigger_silent_sync(self: &Arc<Self>, app: &AppHandle, force: bool) {
    let now = now_ms();
    if !force {
      let last = self.last_sync_timestamp.load(Ordering::SeqCst);
      if now > last && now - last < 30_000 {
        return;
      }
    }
    self.last_sync_timestamp.store(now, Ordering::SeqCst);

    {
      let mgr_gd = Arc::clone(self);
      let app_gd = app.clone();
      tauri::async_runtime::spawn(async move {
        mgr_gd.sync_glados_status(&app_gd, force).await;
      });
    }

    #[cfg(desktop)]
    {
      let warm_targets = {
        let mut locked = self.inner.lock().await;
        if force {
          locked.prewarm_failed.clear();
        }
        Self::evict_expired_warm_views(app, &mut locked);
        locked
          .warm_pool
          .iter()
          .map(|(k, v)| (k.clone(), v.webview_label.clone(), v.view_instance_id))
          .collect::<Vec<_>>()
      };

      for (key, wv_label, vid) in warm_targets {
        if let Some(wv) = app.get_webview(&wv_label) {
          let _ = wv.eval(r#"(() => {
            try {
              if (typeof window.__maamRefreshBackendQuota === 'function') {
                window.__maamRefreshBackendQuota(true);
              }
            } catch (_) {}
          })()"#);

          let mgr = Arc::clone(self);
          let app_handle = app.clone();
          tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(850)).await;
            if let Some(probe) = Self::eval_identity_probe(&wv).await {
              mgr
                .apply_session_state(&app_handle, key.clone(), &probe.session_state, &probe.pending_detail)
                .await;
              mgr.apply_page_error(&app_handle, &key, probe.page_error).await;
              if probe.session_state == "waiting" {
                mgr.maybe_auto_approve(&app_handle, &wv, &key).await;
              }
              if probe.is_auth {
                let resolved_identity = if !probe.email.is_empty() {
                  Some(probe.email)
                } else if !probe.typed.is_empty() {
                  Some(probe.typed)
                } else {
                  None
                };
                mgr
                  .apply_detected_metadata(
                    &app_handle,
                    key,
                    vid,
                    resolved_identity,
                    if probe.avatar.is_empty() {
                      None
                    } else {
                      Some(probe.avatar)
                    },
                    if probe.quota_text.is_empty() {
                      None
                    } else {
                      Some(probe.quota_text)
                    },
                    probe.quota_pct,
                    probe.quota_detail,
                  )
                  .await;
              } else if probe.logged_out {
                mgr.apply_logged_out_state(&app_handle, key, vid).await;
              }
            }
          });
        }
      }

      let mgr_prewarm = Arc::clone(self);
      let app_prewarm = app.clone();
      tauri::async_runtime::spawn(async move {
        mgr_prewarm.prewarm_next_cold_account(&app_prewarm).await;
      });

      let mgr_probe = Arc::clone(self);
      let app_probe = app.clone();
      tauri::async_runtime::spawn(async move {
        mgr_probe.probe_next_cold_account_quota(&app_probe).await;
      });
    }
  }

  /// 额度与视图解耦：用一个不进 warm pool 的临时视图轮流给冷账号刷新额度。
  /// 每次同步最多探一个账号、按游标轮转，不占用保活名额。
  #[cfg(desktop)]
  async fn probe_next_cold_account_quota(self: &Arc<Self>, app: &AppHandle) {
    let (account, view_instance_id) = {
      let mut locked = self.inner.lock().await;
      if locked.quota_probe_running {
        return;
      }
      let active_key = locked
        .active_slot
        .as_ref()
        .map(|s| s.account_key.clone());
      let candidates: Vec<AccountRecord> = locked
        .store
        .accounts
        .iter()
        .filter(|a| get_provider(&a.provider_id).info.enabled)
        .filter(|a| {
          let k = AccountKey {
            provider_id: a.provider_id.clone(),
            uuid: a.uuid.clone(),
          };
          !locked.warm_pool.contains_key(&k)
            && !locked.store.pending_cleanup.contains(&k)
            && !locked.prewarm_failed.contains(&k)
            && active_key.as_ref() != Some(&k)
        })
        .cloned()
        .collect();
      if candidates.is_empty() {
        return;
      }
      let idx = locked.quota_probe_cursor % candidates.len();
      locked.quota_probe_cursor = idx + 1;
      let account = candidates[idx].clone();
      let vid = self.view_counter.fetch_add(1, Ordering::SeqCst);
      let key = AccountKey {
        provider_id: account.provider_id.clone(),
        uuid: account.uuid.clone(),
      };
      locked.transient_probes.insert((key, vid));
      locked.quota_probe_running = true;
      (account, vid)
    };

    let key = AccountKey {
      provider_id: account.provider_id.clone(),
      uuid: account.uuid.clone(),
    };
    let webview_label = format!("account-{view_instance_id}");

    // 主体逻辑放在闭包里执行，收尾（关视图、清标记）无条件执行。
    let run = async {
      let parsed_uuid =
        Uuid::parse_str(&account.uuid).map_err(|e| format!("非法 UUID: {e}"))?;
      let app_data_dir = {
        let locked = self.inner.lock().await;
        locked.app_data_dir.clone()
      };
      let profile_dir = app_data_dir.join("profiles").join(&account.uuid);
      let proxy_url = self.effective_proxy_url().await;
      let allow_blank = Arc::new(AtomicBool::new(true));
      let alive_flag = Arc::new(AtomicBool::new(true));
      let builder = self.build_desktop_account_webview(
        app,
        key.clone(),
        parsed_uuid,
        &profile_dir,
        &webview_label,
        view_instance_id,
        allow_blank,
        alive_flag,
        proxy_url,
        account.gd_cookie.clone(),
        account.gd_domain.clone(),
        account.import_cookie.clone(),
      );
      let main_win = app.get_window("main").ok_or_else(|| "主窗口不存在".to_string())?;
      let (init_pos, init_size) = Self::initial_hidden_child_rect(&main_win);
      let created_wv = main_win
        .add_child(builder, init_pos, init_size)
        .map_err(|err| format!("创建额度探测视图失败: {err}"))?;
      let _ = created_wv.hide();
      platform::verify_desktop_profile_binding(&created_wv, parsed_uuid, &profile_dir).await?;

      let entry_url: Url = entry_url_for(&account);
      let _ = created_wv.navigate(entry_url);

      // 等页面就绪（最多约 9 秒），随后触发后端额度刷新并读取探测结果。
      for _ in 0..30 {
        if Self::eval_paint_ready(&created_wv).await {
          break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
      }
      let _ = created_wv.eval(r#"(() => {
        try {
          if (typeof window.__maamRefreshBackendQuota === 'function') {
            window.__maamRefreshBackendQuota(true);
          }
        } catch (_) {}
      })()"#);
      tokio::time::sleep(std::time::Duration::from_millis(1200)).await;

      if let Some(probe) = Self::eval_identity_probe(&created_wv).await {
        self
          .apply_session_state(app, key.clone(), &probe.session_state, &probe.pending_detail)
          .await;
        self.apply_page_error(app, &key, probe.page_error).await;
        if probe.is_auth {
          let resolved_identity = if !probe.email.is_empty() {
            Some(probe.email)
          } else if !probe.typed.is_empty() {
            Some(probe.typed)
          } else {
            None
          };
          self
            .apply_detected_metadata(
              app,
              key.clone(),
              view_instance_id,
              resolved_identity,
              if probe.avatar.is_empty() { None } else { Some(probe.avatar) },
              if probe.quota_text.is_empty() { None } else { Some(probe.quota_text) },
              probe.quota_pct,
              probe.quota_detail,
            )
            .await;
        } else if probe.logged_out {
          self
            .apply_logged_out_state(app, key.clone(), view_instance_id)
            .await;
        }
      }
      if account.provider_id == ProviderId::muse() {
        if let Some(payload) = Self::eval_chat_search(&created_wv).await {
          if payload.ok {
            let key2 = AccountKey {
              provider_id: account.provider_id.clone(),
              uuid: account.uuid.clone(),
            };
            self.stash_chat_index(&key2, payload.items).await;
          }
        }
      }
      Ok::<(), String>(())
    };
    let _ = run.await;

    if let Some(wv) = app.get_webview(&webview_label) {
      let _ = wv.close();
    }
    let mut locked = self.inner.lock().await;
    locked.transient_probes.remove(&(key, view_instance_id));
    locked.quota_probe_running = false;
  }

  /// 设置保活视图上限（0 表示不限，None 恢复默认 6）。
  pub async fn set_warm_view_limit(
    self: &Arc<Self>,
    app: &AppHandle,
    limit: Option<u32>,
  ) -> Result<ManagerSnapshot, String> {
    if let Some(n) = limit {
      if n != 0 && !(1..=32).contains(&n) {
        return Err("保活上限需为 1~32，或 0 表示不限".to_string());
      }
    }
    let mut locked = self.inner.lock().await;
    let previous = locked.store.warm_view_limit;
    locked.store.warm_view_limit = limit;
    if let Err(err) = save_store_atomic(&locked.store_path, &locked.store) {
      locked.store.warm_view_limit = previous;
      return Err(err);
    }
    #[cfg(desktop)]
    {
      let max = Self::warm_limit(&locked);
      let protect = locked.active_slot.as_ref().map(|s| s.account_key.clone());
      Self::evict_warm_pool_if_needed(app, &mut locked, protect.as_ref(), max);
      Self::apply_desktop_layout_locked(app, &locked);
    }
    let snap = Self::snapshot_from_locked(&locked);
    drop(locked);
    self.emit_snapshot(app, &snap);
    Ok(snap)
  }

  /// 统一切换入口：桌面走完整的槽位/暖池流程，移动端走单窗口流程。
  async fn switch_to(
    self: &Arc<Self>,
    app: &AppHandle,
    key: AccountKey,
    cold: bool,
  ) -> Result<ManagerSnapshot, String> {
    #[cfg(desktop)]
    {
      self.switch_account_internal(app, key, cold).await
    }
    #[cfg(not(desktop))]
    {
      let _ = cold;
      self.mobile_switch_account(app, key).await
    }
  }

  /// 移动端打开账号：新建全屏窗口承载账号服务页，数据仓按账号 UUID 隔离。
  /// 注入返回按钮（点击经 maam-back scheme 拦截后关窗回到账号列表）、
  /// GLaDOS / 导入 Cookie 脚本；打开后异步轮询身份探针回填登录态与额度。
  #[cfg(not(desktop))]
  pub async fn mobile_switch_account(
    self: &Arc<Self>,
    app: &AppHandle,
    key: AccountKey,
  ) -> Result<ManagerSnapshot, String> {
    use tauri::Manager as _;
    let (account, spec) = {
      let locked = self.inner.lock().await;
      let account = locked
        .store
        .accounts
        .iter()
        .find(|a| a.provider_id == key.provider_id && a.uuid == key.uuid)
        .cloned()
        .ok_or("账号不存在")?;
      let spec = get_provider(&key.provider_id);
      (account, spec)
    };
    if !spec.info.enabled {
      return Err(format!("{} 当前待接入，暂不支持打开", spec.info.name));
    }
    let parsed_uuid =
      Uuid::parse_str(&account.uuid).map_err(|_| "无效的账号 UUID".to_string())?;

    // 移动端同时只开一个账号窗口：已有窗口先关（走统一出口，
    // 顺带摘掉它的原生装饰层并清活动槽，随后会被新槽覆盖）。
    {
      let old_label = {
        let locked = self.inner.lock().await;
        locked
          .active_slot
          .as_ref()
          .map(|slot| format!("account-{}", slot.view_instance_id))
      };
      if let Some(old_label) = old_label {
        self.close_mobile_account_window(app, &old_label).await;
      }
    }

    let vid = self.view_counter.fetch_add(1, Ordering::SeqCst);
    let label = format!("account-{vid}");
    let entry_url = entry_url_for(&account);
    let gd_script = if key.provider_id == ProviderId::glados() {
      glados_cookie_script(&account.gd_cookie, &account.gd_domain)
    } else {
      "void 0;".to_string()
    };
    let import_script = if account.import_cookie.trim().is_empty() {
      "void 0;".to_string()
    } else {
      let primary = spec.allowed_hosts.first().cloned().unwrap_or_default();
      import_cookie_script(&account.import_cookie, &spec.allowed_hosts, &primary)
    };
    let init_script = format!("{LOGIN_CAPTURE_INIT_JS}
{gd_script}
{import_script}");

    let label_for_load = label.clone();
    let window = tauri::webview::WebviewWindowBuilder::new(
      app,
      &label,
      tauri::WebviewUrl::External(entry_url),
    )
    .title(spec.info.name.clone())
    .data_store_identifier(*parsed_uuid.as_bytes())
    .initialization_script(init_script)
    .on_page_load(move |webview, payload| {
      #[cfg(target_os = "ios")]
      crate::ios_chrome::page_load_event(
        &webview,
        payload.event() == tauri::webview::PageLoadEvent::Finished,
      );
      #[cfg(not(target_os = "ios"))]
      let _ = (&webview, &label_for_load);
    })
    .build()
    .map_err(|e| format!("打开账号窗口失败: {e}"))?;
    #[cfg(target_os = "ios")]
    crate::platform::constrain_webview_to_safe_area(&window);
    // 原生装饰层：返回按钮 + 加载浮层 + 进度条，窗口一建好就在，
    // 不等网页加载（返回按钮已从注入脚本改原生，见 ios_chrome.rs）。
    #[cfg(target_os = "ios")]
    {
      let saved_pos = {
        let locked = self.inner.lock().await;
        locked.back_btn_positions.get(&account.uuid).copied()
      };
      crate::ios_chrome::install(&window, self, app, &account.uuid, &account.alias, saved_pos);
    }
    let _ = window.set_focus();

    {
      let mut locked = self.inner.lock().await;
      locked.selected_provider_id = key.provider_id.clone();
      locked
        .last_active_per_provider
        .insert(key.provider_id.clone(), key.clone());
      locked.active_slot = Some(ActiveSessionSlot {
        account_key: key.clone(),
        view_instance_id: vid,
        switch_seq: 0,
        committed: true,
      });
    }
    let snap = self.get_snapshot().await;
    self.emit_snapshot(app, &snap);

    // 异步探针：页面加载后分段轮询，回填登录态 / 额度 / 页面异常。
    {
      let mgr = Arc::clone(self);
      let app2 = app.clone();
      let label2 = label.clone();
      let key2 = key.clone();
      tauri::async_runtime::spawn(async move {
        for delay in [2500u64, 4000, 6000, 9000, 12000] {
          tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
          let Some(wv) = app2.get_webview(&label2) else {
            break;
          };
          let Some(probe) = mgr.mobile_eval_probe(&wv).await else {
            continue;
          };
          mgr.apply_page_error(&app2, &key2, probe.page_error).await;
          #[cfg(target_os = "ios")]
          if probe.page_error {
            if let Some(win) = app2.get_webview_window(&label2) {
              crate::ios_chrome::show_error(&win);
            }
          }
          if probe.is_auth {
            let identity = if !probe.email.is_empty() {
              Some(probe.email.clone())
            } else if !probe.typed.is_empty() {
              Some(probe.typed.clone())
            } else {
              None
            };
            mgr
              .apply_detected_metadata(
                &app2,
                key2.clone(),
                vid,
                identity,
                if probe.avatar.is_empty() {
                  None
                } else {
                  Some(probe.avatar.clone())
                },
                if probe.quota_text.is_empty() {
                  None
                } else {
                  Some(probe.quota_text.clone())
                },
                probe.quota_pct,
                probe.quota_detail.clone(),
              )
              .await;
            // 额度走页面内异步抓取（调站点自己的订阅接口），首探针
            // 往往还没回来：没抓到就继续等下一轮，别急着收工。
            // 注意占位文案「正在同步额度…」不算抓到：探针在没数据时
            // 回的就是这句，非空判断会让轮询在第一轮（约 2.5 秒、
            // 页面运行时多半还没就绪）就误以为完成而退出，抓取器
            // 只被触发一次且大概率扑空——iOS 额度一直同步不出来的
            // 根源（桌面靠周期性探针反复触发才没暴露）。
            let quota_ready = (!probe.quota_text.is_empty()
              && probe.quota_text != "正在同步额度…")
              || probe.quota_detail.is_some();
            if quota_ready {
              break;
            }
          } else if probe.logged_out {
            mgr.apply_logged_out_state(&app2, key2.clone(), vid).await;
            break;
          }
        }
      });
    }
    Ok(snap)
  }

  /// 移动端关闭当前账号窗口（删号 / 清理重登时用）。
  #[cfg(not(desktop))]
  pub async fn mobile_close_account_view(&self, app: &AppHandle, key: &AccountKey) {
    use tauri::Manager as _;
    let label = {
      let locked = self.inner.lock().await;
      match &locked.active_slot {
        Some(slot) if &slot.account_key == key => {
          Some(format!("account-{}", slot.view_instance_id))
        }
        _ => None,
      }
    };
    if let Some(label) = label {
      self.close_mobile_account_window(app, &label).await;
    }
  }

  /// 移动端身份探针：与桌面同一份 JS，解析出登录态与额度字段。
  #[cfg(not(desktop))]
  async fn mobile_eval_probe(&self, webview: &tauri::Webview) -> Option<DesktopProbeResult> {
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let tx_cell = Arc::new(std::sync::Mutex::new(Some(tx)));
    let tx_inner = Arc::clone(&tx_cell);
    webview
      .eval_with_callback(IDENTITY_PROBE_JS, move |raw| {
        if let Some(sender) = tx_inner.lock().unwrap().take() {
          let _ = sender.send(raw);
        }
      })
      .ok()?;
    let raw = tokio::time::timeout(std::time::Duration::from_millis(1500), rx)
      .await
      .ok()?
      .ok()?;
    let inner_json = serde_json::from_str::<String>(&raw).ok()?;
    let val = serde_json::from_str::<serde_json::Value>(&inner_json).ok()?;
    let get_str = |k: &str| {
      val
        .get(k)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
    };
    Some(DesktopProbeResult {
      is_auth: val.get("auth").and_then(|v| v.as_bool()).unwrap_or(false),
      logged_out: val
        .get("loggedOut")
        .and_then(|v| v.as_bool())
        .unwrap_or(false),
      typed: get_str("typed"),
      email: get_str("email"),
      avatar: get_str("avatar"),
      quota_text: get_str("quotaText"),
      quota_pct: val
        .get("quotaPct")
        .and_then(|v| v.as_u64())
        .map(|n| n.min(100) as u8),
      quota_detail: val
        .get("quotaDetail")
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value::<QuotaDetail>(v.clone()).ok())
        .filter(|d| !d.plan_label.trim().is_empty() || !d.plan_value.trim().is_empty()),
      pending_hotkey: val
        .get("pendingHotkey")
        .and_then(|v| v.as_u64())
        .map(|n| n as u8),
      session_state: get_str("sessionState"),
      pending_detail: get_str("pendingDetail"),
      page_error: val
        .get("pageError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false),
    })
  }

  #[cfg(desktop)]
  async fn switch_account_internal(
    self: &Arc<Self>,
    app: &AppHandle,
    key: AccountKey,
    is_cold_start: bool,
  ) -> Result<ManagerSnapshot, String> {
    {
      let locked = self.inner.lock().await;
      if let Some(slot) = &locked.active_slot {
        if slot.committed && slot.account_key == key && !is_cold_start {
          #[cfg(desktop)]
          return Ok(Self::snapshot_from_locked(&locked));
        }
      }
    }

    let next_seq = self.current_seq.fetch_add(1, Ordering::SeqCst) + 1;

    #[cfg(desktop)]
    {
      enum DesktopSwitchPlan {
        InstantWarm {
          view_instance_id: u64,
          need_identity_watcher: bool,
        },
        AwaitWarmLoading {
          view_instance_id: u64,
        },
        CreateCold {
          account: AccountRecord,
          app_data_dir: PathBuf,
          view_instance_id: u64,
        },
        Abort(ManagerSnapshot),
      }

      let plan = {
        let mut locked = self.inner.lock().await;
        if !locked.conflicts.is_empty() {
          return Err("存在 UUID 归属冲突，已停留在管理页".to_string());
        }
        if !get_provider(&key.provider_id).info.enabled {
          return Err(format!("{} 尚未开放应用内嵌", get_provider(&key.provider_id).info.name));
        }
        if locked.store.pending_cleanup.contains(&key) {
          self.hide_foreground_slot(app, next_seq, &mut locked).await;
          locked.notice = Some("该账号正在清理本地资料，请稍后重试或重新创建".to_string());
          DesktopSwitchPlan::Abort(Self::snapshot_from_locked(&locked))
        } else {
          let Some(acc) = locked
            .store
            .accounts
            .iter()
            .find(|a| a.provider_id == key.provider_id && a.uuid == key.uuid)
            .cloned()
          else {
            self.hide_foreground_slot(app, next_seq, &mut locked).await;
            locked.notice = Some("账号归属核对失败，已回到管理页".to_string());
            return Ok(Self::snapshot_from_locked(&locked));
          };

          locked.selected_provider_id = key.provider_id.clone();
          locked.notice = None;
          locked.prewarm_failed.remove(&key);
          self.hide_foreground_slot(app, next_seq, &mut locked).await;

          let warm_state = locked.warm_pool.get(&key).and_then(|entry| {
            if app.get_webview(&entry.webview_label).is_some() {
              Some((entry.view_instance_id, entry.paint_ready, entry.watcher_running))
            } else {
              None
            }
          });

          if let Some((vid, paint_ready, watcher_running)) = warm_state {
            if paint_ready {
              let prev_last = locked.store.last_committed.clone();
              locked.store.last_committed = Some(key.clone());
              if let Err(err) = save_store_atomic(&locked.store_path, &locked.store) {
                locked.store.last_committed = prev_last;
                locked.notice = Some(format!("提交账号记录写盘失败: {err}"));
                DesktopSwitchPlan::Abort(Self::snapshot_from_locked(&locked))
              } else {
                locked
                  .last_active_per_provider
                  .insert(key.provider_id.clone(), key.clone());
                locked.active_slot = Some(ActiveSessionSlot {
                  account_key: key.clone(),
                  view_instance_id: vid,
                  switch_seq: next_seq,
                  committed: true,
                });
                self.active_view_id.store(vid, Ordering::SeqCst);
                let title = format!(
                  "{} · {}",
                  get_provider(&key.provider_id).info.short_name,
                  acc.alias
                );
                if let Some(main_win) = app.get_window("main") {
                  let _ = main_win.set_title(&title);
                }
                let need_watcher = !watcher_running;
                if let Some(entry) = locked.warm_pool.get_mut(&key) {
                  entry.last_used_ms = now_ms();
                  if need_watcher {
                    entry.watcher_running = true;
                  }
                }
                Self::apply_desktop_layout_locked(app, &locked);
                DesktopSwitchPlan::InstantWarm {
                  view_instance_id: vid,
                  need_identity_watcher: need_watcher,
                }
              }
            } else {
              if let Some(entry) = locked.warm_pool.get_mut(&key) {
                entry.last_used_ms = now_ms();
              }
              locked.active_slot = Some(ActiveSessionSlot {
                account_key: key.clone(),
                view_instance_id: vid,
                switch_seq: next_seq,
                committed: false,
              });
              self.active_view_id.store(vid, Ordering::SeqCst);
              Self::apply_desktop_layout_locked(app, &locked);
              DesktopSwitchPlan::AwaitWarmLoading {
                view_instance_id: vid,
              }
            }
          } else {
            locked.warm_pool.remove(&key);
            let vid = self.view_counter.fetch_add(1, Ordering::SeqCst);
            let dir = locked.app_data_dir.clone();
            DesktopSwitchPlan::CreateCold {
              account: acc,
              app_data_dir: dir,
              view_instance_id: vid,
            }
          }
        }
      };

      match plan {
        DesktopSwitchPlan::Abort(snap) => Ok(snap),
        DesktopSwitchPlan::InstantWarm {
          view_instance_id,
          need_identity_watcher,
        } => {
          if need_identity_watcher {
            self.spawn_desktop_identity_watcher(app.clone(), key, view_instance_id);
          }
          Ok(self.get_snapshot().await)
        }
        DesktopSwitchPlan::AwaitWarmLoading { view_instance_id } => {
          let _ = view_instance_id;
          Ok(self.get_snapshot().await)
        }
        DesktopSwitchPlan::CreateCold {
          account,
          app_data_dir,
          view_instance_id,
        } => {
          self
            .open_desktop_session(
              app,
              account,
              app_data_dir,
              next_seq,
              view_instance_id,
              is_cold_start,
            )
            .await
        }
      }
    }

  }

  #[cfg(desktop)]
  #[allow(clippy::too_many_arguments)]
  fn build_desktop_account_webview(
    self: &Arc<Self>,
    app: &AppHandle,
    key: AccountKey,
    parsed_uuid: Uuid,
    profile_dir: &std::path::Path,
    webview_label: &str,
    view_instance_id: u64,
    allow_blank: Arc<AtomicBool>,
    alive_flag: Arc<AtomicBool>,
    proxy_url: Option<Url>,
    gd_cookie: String,
    gd_domain: String,
    import_cookie: String,
  ) -> tauri::webview::WebviewBuilder<tauri::Wry> {
    // GLaDOS 视图：同样在页面脚本运行前种下整行 Cookie。
    let gd_init_script = if key.provider_id == ProviderId::glados() {
      glados_cookie_script(&gd_cookie, &gd_domain)
    } else {
      "void 0;".to_string()
    };
    let import_init_script = if import_cookie.trim().is_empty() {
      "void 0;".to_string()
    } else {
      let spec = get_provider(&key.provider_id);
      let primary = spec.allowed_hosts.first().cloned().unwrap_or_default();
      import_cookie_script(&import_cookie, &spec.allowed_hosts, &primary)
    };
    let alive_nav = Arc::clone(&alive_flag);
    let mgr_for_nav = Arc::clone(self);
    let app_for_nav = app.clone();
    let allow_blank_nav = Arc::clone(&allow_blank);
    let provider_id = key.provider_id.clone();
    let provider_id_nav = provider_id.clone();
    let key_for_nav = key.clone();

    let alive_popup = Arc::clone(&alive_flag);
    let active_vid_popup = Arc::clone(&self.active_view_id);
    let mgr_for_popup = Arc::clone(self);
    let app_for_popup = app.clone();
    let key_for_popup = key.clone();
    let popup_counter = Arc::new(AtomicU64::new(1));

    let alive_load = Arc::clone(&alive_flag);
    let mgr_for_load = Arc::clone(self);
    let app_for_load = app.clone();
    let key_for_load = key;

    let proxy_for_popup = proxy_url.clone();

    let mut builder = tauri::webview::WebviewBuilder::new(
      webview_label,
      tauri::WebviewUrl::External("about:blank".parse().expect("valid blank url")),
    )
    .focused(false)
    .background_throttling(tauri::utils::config::BackgroundThrottlingPolicy::Disabled)
    .initialization_script(LOGIN_CAPTURE_INIT_JS)
    .initialization_script(&gd_init_script)
    .initialization_script(&import_init_script)
    .on_navigation(move |url| {
      if !alive_nav.load(Ordering::SeqCst) {
        return false;
      }
      let can_blank = allow_blank_nav.load(Ordering::SeqCst);
      match classify_top_level_url(&provider_id_nav, url, can_blank) {
        NavigationDecision::AllowBlank => true,
        NavigationDecision::AllowHttps => true,
        NavigationDecision::ExternalGoogleOAuth => {
          let mgr_ext = Arc::clone(&mgr_for_nav);
          let app_ext = app_for_nav.clone();
          let key_ext = key_for_nav.clone();
          tauri::async_runtime::spawn(async move {
            mgr_ext
              .notify_external_auth_policy(&app_ext, key_ext, view_instance_id)
              .await;
          });
          false
        }
        NavigationDecision::Deny => false,
      }
    })
    .on_new_window(move |url, features| {
      if !alive_popup.load(Ordering::SeqCst)
        || active_vid_popup.load(Ordering::SeqCst) != view_instance_id
      {
        return tauri::webview::NewWindowResponse::Deny;
      }
      let decision = classify_top_level_url(&provider_id, &url, true);
      match decision {
        NavigationDecision::ExternalGoogleOAuth => {
          let mgr_ext = Arc::clone(&mgr_for_popup);
          let app_ext = app_for_popup.clone();
          let key_ext = key_for_popup.clone();
          tauri::async_runtime::spawn(async move {
            mgr_ext
              .notify_external_auth_policy(&app_ext, key_ext, view_instance_id)
              .await;
          });
          return tauri::webview::NewWindowResponse::Deny;
        }
        NavigationDecision::Deny => {
          return tauri::webview::NewWindowResponse::Deny;
        }
        NavigationDecision::AllowBlank | NavigationDecision::AllowHttps => {}
      }

      let popup_idx = popup_counter.fetch_add(1, Ordering::SeqCst);
      let popup_label = format!("auth-popup-{view_instance_id}-{popup_idx}");
      let popup_label_for_close = popup_label.clone();
      let popup_label_for_slot = popup_label.clone();

      let provider_id_popup = provider_id.clone();
      let alive_popup_nav = Arc::clone(&alive_popup);
      let active_vid_popup_nav = Arc::clone(&active_vid_popup);
      let app_popup_nav = app_for_popup.clone();
      let mgr_popup_nav = Arc::clone(&mgr_for_popup);
      let key_popup_nav = key_for_popup.clone();

      let popup_title = url
        .host_str()
        .map(|h| format!("登录认证 · {h}"))
        .unwrap_or_else(|| "登录认证".to_string());

      let popup_builder = tauri::WebviewWindowBuilder::new(
        &app_for_popup,
        &popup_label,
        tauri::WebviewUrl::External("about:blank".parse().expect("valid blank url")),
      )
      .window_features(features)
      .initialization_script(LOGIN_CAPTURE_INIT_JS)
      .title(&popup_title)
      .on_navigation(move |nav_url| {
        if !alive_popup_nav.load(Ordering::SeqCst)
          || active_vid_popup_nav.load(Ordering::SeqCst) != view_instance_id
        {
          if let Some(pw) = app_popup_nav.get_webview_window(&popup_label_for_close) {
            let _ = pw.close();
          }
          return false;
        }
        match classify_top_level_url(&provider_id_popup, nav_url, true) {
          NavigationDecision::AllowBlank => true,
          NavigationDecision::AllowHttps => {
            if let Some(host) = nav_url.host_str() {
              if let Some(pw) = app_popup_nav.get_webview_window(&popup_label_for_close) {
                let _ = pw.set_title(&format!("登录认证 · {host}"));
              }
            }
            true
          }
          NavigationDecision::ExternalGoogleOAuth => {
            if let Some(pw) = app_popup_nav.get_webview_window(&popup_label_for_close) {
              let _ = pw.close();
            }
            let mgr_ext = Arc::clone(&mgr_popup_nav);
            let app_ext = app_popup_nav.clone();
            let key_ext = key_popup_nav.clone();
            tauri::async_runtime::spawn(async move {
              mgr_ext
                .notify_external_auth_policy(&app_ext, key_ext, view_instance_id)
                .await;
            });
            false
          }
          NavigationDecision::Deny => false,
        }
      });

      // 登录弹窗与主账号视图共用同一代理，避免弹窗流量绕过代理。
      let popup_builder = match &proxy_for_popup {
        Some(proxy) => popup_builder.proxy_url(proxy.clone()),
        None => popup_builder,
      };

      match popup_builder.build() {
        Ok(popup_window) => {
          let mgr_slot = Arc::clone(&mgr_for_popup);
          let app_slot = app_for_popup.clone();
          let key_slot = key_for_popup.clone();
          tauri::async_runtime::spawn(async move {
            mgr_slot
              .register_desktop_popup(&app_slot, key_slot, view_instance_id, popup_label_for_slot)
              .await;
          });
          tauri::webview::NewWindowResponse::Create {
            window: popup_window,
          }
        }
        Err(_) => tauri::webview::NewWindowResponse::Deny,
      }
    })
    .on_page_load(move |_wv, payload| {
      if payload.event() != tauri::webview::PageLoadEvent::Finished {
        return;
      }
      if payload.url().as_str() == "about:blank" {
        return;
      }
      if !alive_load.load(Ordering::SeqCst) {
        return;
      }
      let loaded_url = payload.url().clone();
      let mgr_commit = Arc::clone(&mgr_for_load);
      let app_commit = app_for_load.clone();
      let key_commit = key_for_load.clone();
      tauri::async_runtime::spawn(async move {
        mgr_commit
          .wait_paint_and_finalize_desktop(&app_commit, key_commit, view_instance_id, loaded_url)
          .await;
      });
    });

    #[cfg(target_os = "macos")]
    {
      let _ = profile_dir;
      builder = builder
        .data_store_identifier(*parsed_uuid.as_bytes())
        .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15");
      if let Some(proxy) = &proxy_url {
        builder = builder.proxy_url(proxy.clone());
      }
    }

    builder
  }

  #[cfg(desktop)]
  fn initial_hidden_child_rect(
    main_win: &tauri::Window,
  ) -> (tauri::LogicalPosition<f64>, tauri::LogicalSize<f64>) {
    let (win_w, win_h) = match (main_win.inner_size(), main_win.scale_factor()) {
      (Ok(phys), Ok(scale)) if scale > 0.0 => {
        ((phys.width as f64) / scale, (phys.height as f64) / scale)
      }
      _ => (1280.0, 800.0),
    };
    let left_w = win_w.min(LEFT_PANE_WIDTH);
    let right_w = (win_w - left_w).max(600.0);
    (
      tauri::LogicalPosition::new(win_w.max(2000.0) + 1000.0, 0.0),
      tauri::LogicalSize::new(
        right_w.min(HIDDEN_VIEW_MAX_WIDTH),
        win_h.clamp(400.0, HIDDEN_VIEW_MAX_HEIGHT),
      ),
    )
  }

  #[cfg(desktop)]
  async fn open_desktop_session(
    self: &Arc<Self>,
    app: &AppHandle,
    account: AccountRecord,
    app_data_dir: PathBuf,
    expected_seq: u64,
    view_instance_id: u64,
    is_cold_start: bool,
  ) -> Result<ManagerSnapshot, String> {
    let parsed_uuid = Uuid::parse_str(&account.uuid).map_err(|e| format!("非法 UUID: {e}"))?;
    let profile_dir = app_data_dir.join("profiles").join(&account.uuid);

    let _ = is_cold_start;

    let main_win = app
      .get_window("main")
      .ok_or_else(|| "主窗口不存在".to_string())?;

    let webview_label = format!("account-{view_instance_id}");
    let allow_blank = Arc::new(AtomicBool::new(true));
    let alive_flag = Arc::new(AtomicBool::new(true));
    let key = AccountKey {
      provider_id: account.provider_id.clone(),
      uuid: account.uuid.clone(),
    };

    {
      let mut locked = self.inner.lock().await;
      if self.current_seq.load(Ordering::SeqCst) != expected_seq {
        return Ok(Self::snapshot_from_locked(&locked));
      }
      locked.active_slot = Some(ActiveSessionSlot {
        account_key: key.clone(),
        view_instance_id,
        switch_seq: expected_seq,
        committed: false,
      });
      self.active_view_id.store(view_instance_id, Ordering::SeqCst);
      locked.warm_pool.insert(
        key.clone(),
        WarmDesktopEntry {
          account_key: key.clone(),
          view_instance_id,
          webview_label: webview_label.clone(),
          popup_label: None,
          paint_ready: false,
          last_url: None,
          captured_identity_hint: None,
          watcher_running: false,
          last_used_ms: now_ms(),
          created_ms: now_ms(),
          alive_flag: Arc::clone(&alive_flag),
        },
      );
      let limit = Self::warm_limit(&locked);
      Self::evict_warm_pool_if_needed(app, &mut locked, Some(&key), limit);
    }

    let proxy_url = self.effective_proxy_url().await;

    let builder = self.build_desktop_account_webview(
      app,
      key.clone(),
      parsed_uuid,
      &profile_dir,
      &webview_label,
      view_instance_id,
      allow_blank,
      Arc::clone(&alive_flag),
      proxy_url,
      account.gd_cookie.clone(),
      account.gd_domain.clone(),
      account.import_cookie.clone(),
    );

    let (init_pos, init_size) = Self::initial_hidden_child_rect(&main_win);
    let created_wv = match main_win.add_child(builder, init_pos, init_size) {
      Ok(wv) => wv,
      Err(err) => {
        alive_flag.store(false, Ordering::SeqCst);
        let mut locked = self.inner.lock().await;
        locked.warm_pool.remove(&key);
        if self.current_seq.load(Ordering::SeqCst) == expected_seq {
          locked.active_slot = None;
          self.active_view_id.store(0, Ordering::SeqCst);
          locked.notice = Some(format!("创建独立账号视图失败: {err}"));
          Self::apply_desktop_layout_locked(app, &locked);
        }
        return Ok(Self::snapshot_from_locked(&locked));
      }
    };
    let _ = created_wv.hide();

    if let Err(verify_err) =
      platform::verify_desktop_profile_binding(&created_wv, parsed_uuid, &profile_dir).await
    {
      alive_flag.store(false, Ordering::SeqCst);
      let _ = created_wv.close();
      let mut locked = self.inner.lock().await;
      locked.warm_pool.remove(&key);
      if self.current_seq.load(Ordering::SeqCst) == expected_seq {
        locked.active_slot = None;
        self.active_view_id.store(0, Ordering::SeqCst);
        locked.notice = Some(verify_err);
        Self::apply_desktop_layout_locked(app, &locked);
      }
      return Ok(Self::snapshot_from_locked(&locked));
    }

    if !alive_flag.load(Ordering::SeqCst) {
      let _ = created_wv.close();
      return Ok(self.get_snapshot().await);
    }

    let entry_url: Url = entry_url_for(&account);

    if let Err(nav_err) = created_wv.navigate(entry_url) {
      alive_flag.store(false, Ordering::SeqCst);
      let _ = created_wv.close();
      let mut locked = self.inner.lock().await;
      locked.warm_pool.remove(&key);
      if self.current_seq.load(Ordering::SeqCst) == expected_seq {
        locked.active_slot = None;
        self.active_view_id.store(0, Ordering::SeqCst);
        locked.notice = Some(format!("导航到服务入口失败: {nav_err}"));
        Self::apply_desktop_layout_locked(app, &locked);
      }
      return Ok(Self::snapshot_from_locked(&locked));
    }

    Ok(self.get_snapshot().await)
  }

  #[cfg(desktop)]
  async fn eval_paint_ready(webview: &tauri::Webview) -> bool {
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let tx_cell = Arc::new(std::sync::Mutex::new(Some(tx)));
    let tx_inner = Arc::clone(&tx_cell);
    if webview
      .eval_with_callback(DOM_PAINT_READY_JS, move |raw| {
        if let Some(sender) = tx_inner.lock().unwrap().take() {
          let _ = sender.send(raw);
        }
      })
      .is_err()
    {
      return false;
    }

    match tokio::time::timeout(std::time::Duration::from_millis(600), rx).await {
      Ok(Ok(raw)) => raw.trim() == "true",
      _ => false,
    }
  }

  #[cfg(desktop)]
  async fn wait_paint_and_finalize_desktop(
    self: &Arc<Self>,
    app: &AppHandle,
    key: AccountKey,
    view_instance_id: u64,
    loaded_url: Url,
  ) {
    if classify_top_level_url(&key.provider_id, &loaded_url, false) != NavigationDecision::AllowHttps {
      return;
    }

    let wv_label_opt = {
      let locked = self.inner.lock().await;
      locked.warm_pool.get(&key).and_then(|e| {
        if e.view_instance_id == view_instance_id {
          Some((e.webview_label.clone(), e.paint_ready))
        } else {
          None
        }
      })
    };

    let Some((wv_label, already_ready)) = wv_label_opt else {
      return;
    };

    if !already_ready {
      for _ in 0..45 {
        let Some(wv) = app.get_webview(&wv_label) else {
          return;
        };
        if Self::eval_paint_ready(&wv).await {
          tokio::time::sleep(std::time::Duration::from_millis(80)).await;
          break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
      }
    }

    let check_params = {
      let locked = self.inner.lock().await;
      locked.warm_pool.get(&key).and_then(|e| {
        if e.view_instance_id == view_instance_id {
          Some((
            e.webview_label.clone(),
            locked.app_data_dir.join("profiles").join(&key.uuid),
          ))
        } else {
          None
        }
      })
    };

    let Some((wv_label, expected_dir)) = check_params else {
      return;
    };
    let Ok(parsed_uuid) = Uuid::parse_str(&key.uuid) else {
      return;
    };
    let Some(wv) = app.get_webview(&wv_label) else {
      return;
    };

    if let Err(err) =
      platform::verify_desktop_profile_binding(&wv, parsed_uuid, &expected_dir).await
    {
      let snap = {
        let mut locked = self.inner.lock().await;
        if let Some(entry) = locked.warm_pool.remove(&key) {
          Self::close_warm_entry(app, entry);
        }
        let is_fg = locked
          .active_slot
          .as_ref()
          .map(|s| s.account_key == key && s.view_instance_id == view_instance_id)
          .unwrap_or(false);
        if is_fg {
          locked.active_slot = None;
          self.active_view_id.store(0, Ordering::SeqCst);
          locked.notice = Some(err);
          Self::apply_desktop_layout_locked(app, &locked);
        }
        Self::snapshot_from_locked(&locked)
      };
      self.emit_snapshot(app, &snap);
      return;
    }

    let (snap_opt, start_watcher) = {
      let mut locked = self.inner.lock().await;
      if !locked.conflicts.is_empty() || locked.store.pending_cleanup.contains(&key) {
        if let Some(entry) = locked.warm_pool.remove(&key) {
          Self::close_warm_entry(app, entry);
        }
        return;
      }
      let Some(acc) = locked
        .store
        .accounts
        .iter()
        .find(|a| a.provider_id == key.provider_id && a.uuid == key.uuid)
        .cloned()
      else {
        if let Some(entry) = locked.warm_pool.remove(&key) {
          Self::close_warm_entry(app, entry);
        }
        return;
      };

      let mut need_watcher = false;
      if let Some(entry) = locked.warm_pool.get_mut(&key) {
        if entry.view_instance_id != view_instance_id {
          return;
        }
        entry.paint_ready = true;
        entry.last_url = Some(loaded_url);
        if !entry.watcher_running {
          entry.watcher_running = true;
          need_watcher = true;
        }
      } else {
        return;
      }

      let is_foreground_waiting = locked
        .active_slot
        .as_ref()
        .map(|s| s.account_key == key && s.view_instance_id == view_instance_id && !s.committed)
        .unwrap_or(false);

      if is_foreground_waiting {
        let prev_last = locked.store.last_committed.clone();
        locked.store.last_committed = Some(key.clone());
        if let Err(err) = save_store_atomic(&locked.store_path, &locked.store) {
          locked.store.last_committed = prev_last;
          locked.active_slot = None;
          self.active_view_id.store(0, Ordering::SeqCst);
          locked.notice = Some(format!("提交账号记录写盘失败，已回退管理页: {err}"));
          Self::apply_desktop_layout_locked(app, &locked);
          (Some(Self::snapshot_from_locked(&locked)), false)
        } else {
          if let Some(slot) = &mut locked.active_slot {
            slot.committed = true;
          }
          if let Some(entry) = locked.warm_pool.get_mut(&key) {
            entry.last_used_ms = now_ms();
          }
          locked
            .last_active_per_provider
            .insert(key.provider_id.clone(), key.clone());
          let title = format!(
            "{} · {}",
            get_provider(&key.provider_id).info.short_name,
            acc.alias
          );
          if let Some(main_win) = app.get_window("main") {
            let _ = main_win.set_title(&title);
          }
          Self::apply_desktop_layout_locked(app, &locked);
          (Some(Self::snapshot_from_locked(&locked)), need_watcher)
        }
      } else {
        (Some(Self::snapshot_from_locked(&locked)), need_watcher)
      }
    };

    if start_watcher {
      self.spawn_desktop_identity_watcher(app.clone(), key, view_instance_id);
    }

    if let Some(snap) = snap_opt {
      self.emit_snapshot(app, &snap);
    }

    let mgr_next = Arc::clone(self);
    let app_next = app.clone();
    tauri::async_runtime::spawn(async move {
      tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
      mgr_next.prewarm_next_cold_account(&app_next).await;
    });
  }

  #[cfg(desktop)]
  async fn prewarm_desktop_account(
    self: &Arc<Self>,
    app: &AppHandle,
    account: AccountRecord,
  ) -> Result<(), String> {
    let key = AccountKey {
      provider_id: account.provider_id.clone(),
      uuid: account.uuid.clone(),
    };
    let app_data_dir = {
      let locked = self.inner.lock().await;
      if locked.warm_pool.contains_key(&key)
        || locked.store.pending_cleanup.contains(&key)
        || locked.warm_pool.len() >= Self::warm_limit(&locked)
      {
        return Ok(());
      }
      locked.app_data_dir.clone()
    };

    let parsed_uuid = Uuid::parse_str(&account.uuid).map_err(|e| format!("非法 UUID: {e}"))?;
    let profile_dir = app_data_dir.join("profiles").join(&account.uuid);

    let view_instance_id = self.view_counter.fetch_add(1, Ordering::SeqCst);
    let webview_label = format!("account-{view_instance_id}");
    let allow_blank = Arc::new(AtomicBool::new(true));
    let alive_flag = Arc::new(AtomicBool::new(true));

    {
      let mut locked = self.inner.lock().await;
      if locked.warm_pool.contains_key(&key) || locked.warm_pool.len() >= Self::warm_limit(&locked) {
        return Ok(());
      }
      locked.warm_pool.insert(
        key.clone(),
        WarmDesktopEntry {
          account_key: key.clone(),
          view_instance_id,
          webview_label: webview_label.clone(),
          popup_label: None,
          paint_ready: false,
          last_url: None,
          captured_identity_hint: None,
          watcher_running: false,
          last_used_ms: 0,
          created_ms: now_ms(),
          alive_flag: Arc::clone(&alive_flag),
        },
      );
    }

    let proxy_url = self.effective_proxy_url().await;

    let builder = self.build_desktop_account_webview(
      app,
      key.clone(),
      parsed_uuid,
      &profile_dir,
      &webview_label,
      view_instance_id,
      allow_blank,
      Arc::clone(&alive_flag),
      proxy_url,
      account.gd_cookie.clone(),
      account.gd_domain.clone(),
      account.import_cookie.clone(),
    );

    let sync_res = (|| {
      let main_win = app.get_window("main").ok_or_else(|| "主窗口不存在".to_string())?;
      let (init_pos, init_size) = Self::initial_hidden_child_rect(&main_win);
      let created_wv = main_win
        .add_child(builder, init_pos, init_size)
        .map_err(|err| format!("创建预热视图失败: {err}"))?;
      let _ = created_wv.hide();
      Ok(platform::verify_desktop_profile_binding(
        &created_wv,
        parsed_uuid,
        &profile_dir,
      ))
    })();

    let verify_fut = match sync_res {
      Ok(fut) => fut,
      Err(err) => {
        alive_flag.store(false, Ordering::SeqCst);
        let mut locked = self.inner.lock().await;
        locked.warm_pool.remove(&key);
        return Err(err);
      }
    };

    if let Err(err) = verify_fut.await {
      alive_flag.store(false, Ordering::SeqCst);
      if let Some(wv) = app.get_webview(&webview_label) {
        let _ = wv.close();
      }
      let mut locked = self.inner.lock().await;
      locked.warm_pool.remove(&key);
      return Err(format!("验证预热隔离失败: {err}"));
    }

    if !alive_flag.load(Ordering::SeqCst) {
      if let Some(wv) = app.get_webview(&webview_label) {
        let _ = wv.close();
      }
      return Ok(());
    }

    let entry_url: Url = entry_url_for(&account);

    if let Some(wv) = app.get_webview(&webview_label) {
      let _ = wv.navigate(entry_url);
    }

    Ok(())
  }

  #[cfg(desktop)]
  pub fn prewarm_next_cold_account(
    self: &Arc<Self>,
    app: &AppHandle,
  ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    let mgr = Arc::clone(self);
    let app_handle = app.clone();
    Box::pin(async move {
      let next_cold = {
        let locked = mgr.inner.lock().await;
        if locked.warm_pool.len() >= Self::warm_limit(&locked) {
          None
        } else {
          locked
            .store
            .accounts
            .iter()
            .filter(|a| get_provider(&a.provider_id).info.enabled)
            .filter(|a| Self::provider_warm_eligible(&a.provider_id))
            .find(|a| {
              let k = AccountKey {
                provider_id: a.provider_id.clone(),
                uuid: a.uuid.clone(),
              };
              !locked.warm_pool.contains_key(&k)
                && !locked.store.pending_cleanup.contains(&k)
                && !locked.prewarm_failed.contains(&k)
                && locked
                  .warm_ttl_evicted_ms
                  .get(&k)
                  .map(|ts| now_ms().saturating_sub(*ts) > WARM_TTL_EVICT_COOLDOWN_MS)
                  .unwrap_or(true)
            })
            .cloned()
        }
      };

      if let Some(account) = next_cold {
        let failed_key = AccountKey {
          provider_id: account.provider_id.clone(),
          uuid: account.uuid.clone(),
        };
        if mgr.prewarm_desktop_account(&app_handle, account).await.is_err() {
          {
            let mut locked = mgr.inner.lock().await;
            locked.prewarm_failed.insert(failed_key);
          }
          tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
          mgr.prewarm_next_cold_account(&app_handle).await;
        }
      }
    })
  }

  #[cfg(desktop)]
  async fn register_desktop_popup(
    &self,
    app: &AppHandle,
    key: AccountKey,
    view_instance_id: u64,
    popup_label: String,
  ) {
    let mut locked = self.inner.lock().await;
    if self.active_view_id.load(Ordering::SeqCst) != view_instance_id {
      if let Some(pw) = app.get_webview_window(&popup_label) {
        let _ = pw.close();
      }
      return;
    }
    let Some(entry) = locked.warm_pool.get_mut(&key) else {
      if let Some(pw) = app.get_webview_window(&popup_label) {
        let _ = pw.close();
      }
      return;
    };
    if entry.view_instance_id != view_instance_id {
      if let Some(pw) = app.get_webview_window(&popup_label) {
        let _ = pw.close();
      }
      return;
    }
    if let Some(prev_popup) = entry.popup_label.replace(popup_label) {
      if let Some(pw) = app.get_webview_window(&prev_popup) {
        let _ = pw.close();
      }
    }
  }

  async fn notify_external_auth_policy(
    &self,
    app: &AppHandle,
    key: AccountKey,
    view_instance_id: u64,
  ) {
    let snap_opt = {
      let mut locked = self.inner.lock().await;
      let matches = locked
        .active_slot
        .as_ref()
        .map(|s| s.account_key == key && s.view_instance_id == view_instance_id)
        .unwrap_or(false);
      if !matches {
        return;
      }
      let cur_seq = self.current_seq.load(Ordering::SeqCst);
      let entry_ok = Url::parse(&get_provider(&key.provider_id).info.entry_url)
        .map(|u| is_verified_callback_origin(&key.provider_id, &u))
        .unwrap_or(false);
      locked.pending_external_auth = Some(PendingExternalAuth {
        account_key: key.clone(),
        switch_seq: cur_seq,
        nonce: format!("{}-{}", key.provider_id.as_str(), Uuid::new_v4().simple()),
      });
      if !entry_ok || locked.pending_external_auth.is_some() {
        locked.pending_external_auth = None;
      }
      locked.notice = Some(
        "Google OAuth 按政策禁止内嵌 WebView，且系统浏览器回跳暂无法绑定到当前独立浏览资料，请使用邮箱、手机号或已验收方式登录"
          .to_string(),
      );
      Some(Self::snapshot_from_locked(&locked))
    };

    if let Some(snap) = snap_opt {
      self.emit_snapshot(app, &snap);
    }
  }
  #[cfg(desktop)]
  fn spawn_desktop_identity_watcher(
    self: &Arc<Self>,
    app: AppHandle,
    key: AccountKey,
    view_instance_id: u64,
  ) {
    let mgr = Arc::clone(self);
    tauri::async_runtime::spawn(async move {
      let mut tick_count: u32 = 0;
      let mut consecutive_logged_out: u8 = 0;
      loop {
        let delay_ms = if tick_count < 6 { 950 } else { 6500 };
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        tick_count = tick_count.saturating_add(1);

        let labels_opt = {
          let locked = mgr.inner.lock().await;
          let account_exists = locked
            .store
            .accounts
            .iter()
            .any(|a| a.provider_id == key.provider_id && a.uuid == key.uuid);
          if !account_exists {
            None
          } else {
            locked.warm_pool.get(&key).and_then(|e| {
              if e.view_instance_id == view_instance_id && e.alive_flag.load(Ordering::SeqCst) {
                Some((e.webview_label.clone(), e.popup_label.clone()))
              } else {
                None
              }
            })
          }
        };

        let Some((wv_label, popup_label)) = labels_opt else {
          let mut locked = mgr.inner.lock().await;
          if let Some(entry) = locked.warm_pool.get_mut(&key) {
            if entry.view_instance_id == view_instance_id {
              entry.watcher_running = false;
            }
          }
          break;
        };

        if let Some(p_label) = popup_label {
          if let Some(p_wv) = app.get_webview(&p_label) {
            if let Some(probe) = Self::eval_identity_probe(&p_wv).await {
              if !probe.typed.is_empty() {
                let mut locked = mgr.inner.lock().await;
                if let Some(entry) = locked.warm_pool.get_mut(&key) {
                  if entry.view_instance_id == view_instance_id {
                    entry.captured_identity_hint = Some(probe.typed);
                  }
                }
              }
            }
          }
        }

        let Some(main_wv) = app.get_webview(&wv_label) else {
          let mut locked = mgr.inner.lock().await;
          if let Some(entry) = locked.warm_pool.get_mut(&key) {
            if entry.view_instance_id == view_instance_id {
              entry.watcher_running = false;
            }
          }
          break;
        };
        let Some(probe) = Self::eval_identity_probe(&main_wv).await else {
          continue;
        };

        mgr
          .apply_session_state(&app, key.clone(), &probe.session_state, &probe.pending_detail)
          .await;
        mgr.apply_page_error(&app, &key, probe.page_error).await;
        if probe.session_state == "waiting" {
          mgr.maybe_auto_approve(&app, &main_wv, &key).await;
        }

        if let Some(idx) = probe.pending_hotkey {
          let mgr_hotkey = Arc::clone(&mgr);
          let app_hotkey = app.clone();
          tauri::async_runtime::spawn(async move {
            let _ = mgr_hotkey.switch_account_by_index(&app_hotkey, idx).await;
          });
        }

        let resolved_identity = {
          let mut locked = mgr.inner.lock().await;
          if let Some(entry) = locked.warm_pool.get_mut(&key) {
            if entry.view_instance_id == view_instance_id {
              if !probe.typed.is_empty() {
                entry.captured_identity_hint = Some(probe.typed);
              }
              if probe.is_auth {
                if !probe.email.is_empty() {
                  Some(probe.email)
                } else {
                  entry.captured_identity_hint.clone()
                }
              } else {
                None
              }
            } else {
              None
            }
          } else {
            None
          }
        };

        if probe.is_auth {
          consecutive_logged_out = 0;
          mgr
            .apply_detected_metadata(
              &app,
              key.clone(),
              view_instance_id,
              resolved_identity,
              if probe.avatar.is_empty() {
                None
              } else {
                Some(probe.avatar)
              },
              if probe.quota_text.is_empty() {
                None
              } else {
                Some(probe.quota_text)
              },
              probe.quota_pct,
              probe.quota_detail,
            )
            .await;
        } else if probe.logged_out {
          consecutive_logged_out = consecutive_logged_out.saturating_add(1);
          if consecutive_logged_out >= 2 {
            mgr
              .apply_logged_out_state(&app, key.clone(), view_instance_id)
              .await;
          }
        } else {
          consecutive_logged_out = 0;
        }
      }
    });
  }

  #[cfg(desktop)]
  async fn eval_identity_probe(webview: &tauri::Webview) -> Option<DesktopProbeResult> {
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let tx_cell = Arc::new(std::sync::Mutex::new(Some(tx)));
    let tx_inner = Arc::clone(&tx_cell);
    webview
      .eval_with_callback(IDENTITY_PROBE_JS, move |raw| {
        if let Some(sender) = tx_inner.lock().unwrap().take() {
          let _ = sender.send(raw);
        }
      })
      .ok()?;

    let raw = tokio::time::timeout(std::time::Duration::from_millis(1200), rx)
      .await
      .ok()?
      .ok()?;

    let inner_json = serde_json::from_str::<String>(&raw).ok()?;
    let val = serde_json::from_str::<serde_json::Value>(&inner_json).ok()?;
    let is_auth = val.get("auth").and_then(|v| v.as_bool()).unwrap_or(false);
    let logged_out = val.get("loggedOut").and_then(|v| v.as_bool()).unwrap_or(false);
    let typed = val
      .get("typed")
      .and_then(|v| v.as_str())
      .unwrap_or("")
      .trim()
      .to_string();
    let email = val
      .get("email")
      .and_then(|v| v.as_str())
      .unwrap_or("")
      .trim()
      .to_string();
    let avatar = val
      .get("avatar")
      .and_then(|v| v.as_str())
      .unwrap_or("")
      .trim()
      .to_string();
    let quota_text = val
      .get("quotaText")
      .and_then(|v| v.as_str())
      .unwrap_or("")
      .trim()
      .to_string();
    let quota_pct = val
      .get("quotaPct")
      .and_then(|v| v.as_u64())
      .map(|n| n.min(100) as u8);
    let quota_detail = val
      .get("quotaDetail")
      .filter(|v| !v.is_null())
      .and_then(|v| serde_json::from_value::<QuotaDetail>(v.clone()).ok())
      .filter(|d| !d.plan_label.trim().is_empty() || !d.plan_value.trim().is_empty());
    let pending_hotkey = val
      .get("pendingHotkey")
      .and_then(|v| v.as_u64())
      .map(|n| n as u8);
    let session_state = val
      .get("sessionState")
      .and_then(|v| v.as_str())
      .unwrap_or("unknown")
      .trim()
      .to_string();

    let page_error = val.get("pageError").and_then(|v| v.as_bool()).unwrap_or(false);
    let pending_detail = val
      .get("pendingDetail")
      .and_then(|v| v.as_str())
      .unwrap_or("")
      .trim()
      .to_string();

    Some(DesktopProbeResult {
      is_auth,
      logged_out,
      typed,
      email,
      avatar,
      quota_text,
      quota_pct,
      quota_detail,
      pending_hotkey,
      session_state,
      pending_detail,
      page_error,
    })
  }

  /// 通用 JS 求值：回调拿到的原始值按 JSON 字符串解开（与身份探针同款约定）。
  async fn eval_js_string(webview: &tauri::Webview, js: &str, timeout_ms: u64) -> Option<String> {
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let tx_cell = Arc::new(std::sync::Mutex::new(Some(tx)));
    let tx_inner = Arc::clone(&tx_cell);
    webview
      .eval_with_callback(js, move |raw| {
        if let Some(sender) = tx_inner.lock().unwrap().take() {
          let _ = sender.send(raw);
        }
      })
      .ok()?;
    let raw = tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), rx)
      .await
      .ok()?
      .ok()?;
    serde_json::from_str::<String>(&raw).ok()
  }

  /// 在一个已加载 muse.ai 的视图里跑全局搜索脚本：kickoff 后轮询结果。
  async fn eval_chat_search(webview: &tauri::Webview) -> Option<ChatSearchPayload> {
    Self::eval_js_string(webview, CHAT_SEARCH_KICKOFF_JS, 1500).await?;
    for _ in 0..24 {
      tokio::time::sleep(std::time::Duration::from_millis(300)).await;
      if let Some(v) = Self::eval_js_string(webview, CHAT_SEARCH_POLL_JS, 1200).await {
        if v != "pending" {
          return serde_json::from_str::<ChatSearchPayload>(&v).ok();
        }
      }
    }
    None
  }

  /// 冷账号：临时拉起一个隐藏视图（与额度探测同款脚手架），搜完即关。
  #[cfg(desktop)]
  async fn search_via_transient_view(
    self: &Arc<Self>,
    app: &AppHandle,
    account: &AccountRecord,
    view_instance_id: u64,
  ) -> Option<ChatSearchPayload> {
    let key = AccountKey {
      provider_id: account.provider_id.clone(),
      uuid: account.uuid.clone(),
    };
    let parsed_uuid = Uuid::parse_str(&account.uuid).ok()?;
    let app_data_dir = {
      let locked = self.inner.lock().await;
      locked.app_data_dir.clone()
    };
    let profile_dir = app_data_dir.join("profiles").join(&account.uuid);
    let proxy_url = self.effective_proxy_url().await;
    let allow_blank = Arc::new(AtomicBool::new(true));
    let alive_flag = Arc::new(AtomicBool::new(true));
    let webview_label = format!("account-{view_instance_id}");
    let builder = self.build_desktop_account_webview(
      app,
      key.clone(),
      parsed_uuid,
      &profile_dir,
      &webview_label,
      view_instance_id,
      allow_blank,
      alive_flag,
      proxy_url,
      account.gd_cookie.clone(),
      account.gd_domain.clone(),
      account.import_cookie.clone(),
    );
    let main_win = app.get_window("main")?;
    let (init_pos, init_size) = Self::initial_hidden_child_rect(&main_win);
    let created_wv = main_win.add_child(builder, init_pos, init_size).ok()?;
    let _ = created_wv.hide();
    platform::verify_desktop_profile_binding(&created_wv, parsed_uuid, &profile_dir)
      .await
      .ok()?;
    let _ = created_wv.navigate(entry_url_for(account));
    for _ in 0..30 {
      if Self::eval_paint_ready(&created_wv).await {
        break;
      }
      tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    Self::eval_chat_search(&created_wv).await
  }

  /// 搜一个账号：有活视图直接用，没有就走临时视图。
  #[cfg(desktop)]
  async fn search_one_account(
    self: &Arc<Self>,
    app: &AppHandle,
    account: &AccountRecord,
  ) -> Option<ChatSearchPayload> {
    let key = AccountKey {
      provider_id: account.provider_id.clone(),
      uuid: account.uuid.clone(),
    };
    let warm_label = {
      let locked = self.inner.lock().await;
      locked.warm_pool.get(&key).map(|e| e.webview_label.clone())
    };
    if let Some(label) = warm_label {
      if let Some(wv) = app.get_webview(&label) {
        return Self::eval_chat_search(&wv).await;
      }
    }
    let vid = self.view_counter.fetch_add(1, Ordering::SeqCst);
    {
      let mut locked = self.inner.lock().await;
      locked.transient_probes.insert((key.clone(), vid));
    }
    let result = self.search_via_transient_view(app, account, vid).await;
    if let Some(wv) = app.get_webview(&format!("account-{vid}")) {
      let _ = wv.close();
    }
    let mut locked = self.inner.lock().await;
    locked.transient_probes.remove(&(key, vid));
    result
  }

  fn chat_index_path(app_data_dir: &std::path::Path) -> PathBuf {
    app_data_dir.join("chat-index.json")
  }

  fn back_btn_positions_path(app_data_dir: &std::path::Path) -> PathBuf {
    app_data_dir.join("mobile-chrome.json")
  }

  fn load_back_btn_positions_file(
    app_data_dir: &std::path::Path,
  ) -> HashMap<String, (f64, f64)> {
    let mut map = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(Self::back_btn_positions_path(app_data_dir)) {
      if let Ok(raw) = serde_json::from_str::<HashMap<String, [f64; 2]>>(&text) {
        for (uuid, xy) in raw {
          map.insert(uuid, (xy[0], xy[1]));
        }
      }
    }
    map
  }

  fn save_back_btn_positions_locked(locked: &InnerState) {
    let raw: HashMap<String, [f64; 2]> = locked
      .back_btn_positions
      .iter()
      .map(|(u, (x, y))| (u.clone(), [*x, *y]))
      .collect();
    if let Ok(text) = serde_json::to_string(&raw) {
      let path = Self::back_btn_positions_path(&locked.app_data_dir);
      let tmp = path.with_extension("json.tmp");
      if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
      }
    }
  }

  /// iOS 原生返回按钮拖动结束后落盘位置（按账号）。
  pub async fn save_back_btn_position(&self, uuid: &str, x: f64, y: f64) {
    let mut locked = self.inner.lock().await;
    locked.back_btn_positions.insert(uuid.to_string(), (x, y));
    Self::save_back_btn_positions_locked(&locked);
  }

  /// 移动端关账号窗口的统一出口：先摘原生装饰层（iOS），再关窗，
  /// 最后清活动槽并推新快照。返回按钮 / 切账号 / 删号都走这里。
  #[cfg(not(desktop))]
  pub async fn close_mobile_account_window(
    &self,
    app: &AppHandle,
    label: &str,
  ) {
    use tauri::Manager as _;
    #[cfg(target_os = "ios")]
    crate::ios_chrome::uninstall(app, label);
    if let Some(win) = app.get_webview_window(label) {
      let _ = win.close();
    }
    let cleared = {
      let mut locked = self.inner.lock().await;
      match &locked.active_slot {
        Some(slot) if format!("account-{}", slot.view_instance_id) == label => {
          locked.active_slot = None;
          true
        }
        _ => false,
      }
    };
    if cleared {
      let snap = self.get_snapshot().await;
      self.emit_snapshot(app, &snap);
    }
  }

  fn custom_sites_path(app_data_dir: &std::path::Path) -> PathBuf {
    app_data_dir.join("custom-sites.json")
  }

  fn load_custom_sites_file(app_data_dir: &std::path::Path) -> Vec<CustomSiteDef> {
    std::fs::read_to_string(Self::custom_sites_path(app_data_dir))
      .ok()
      .and_then(|text| serde_json::from_str::<Vec<CustomSiteDef>>(&text).ok())
      .unwrap_or_default()
  }

  fn save_custom_sites_file(&self, locked: &InnerState) {
    if let Ok(text) = serde_json::to_string_pretty(&locked.custom_sites) {
      let _ = std::fs::write(Self::custom_sites_path(&locked.app_data_dir), text);
    }
  }

  fn reregister_custom_sites(&self, locked: &InnerState) {
    crate::providers::register_custom_providers(
      locked
        .custom_sites
        .iter()
        .filter_map(|d| crate::providers::make_custom_spec(&d.id, &d.name, &d.entry_url))
        .collect(),
    );
  }

  /// 新增自定义服务：任意 https 站点，之后可像内置服务一样加账号隔离登录。
  pub async fn add_custom_site(
    &self,
    name: String,
    entry_url: String,
  ) -> Result<ManagerSnapshot, String> {
    let name = name.trim().to_string();
    if name.is_empty() {
      return Err("服务名称不能为空".to_string());
    }
    let parsed = Url::parse(entry_url.trim()).map_err(|_| "网址格式不正确".to_string())?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
      return Err("只支持 https 网址".to_string());
    }
    let mut locked = self.inner.lock().await;
    if locked
      .custom_sites
      .iter()
      .any(|d| d.entry_url.eq_ignore_ascii_case(entry_url.trim()))
    {
      return Err("这个网址已经添加过了".to_string());
    }
    let def = CustomSiteDef {
      id: Uuid::new_v4().hyphenated().to_string(),
      name,
      entry_url: entry_url.trim().to_string(),
    };
    locked.custom_sites.push(def.clone());
    self.reregister_custom_sites(&locked);
    self.save_custom_sites_file(&locked);
    locked.selected_provider_id = ProviderId::custom(&def.id);
    Ok(Self::snapshot_from_locked(&locked))
  }

  /// 删除自定义服务。名下有账号时默认拒绝；delete_accounts 为真则先逐个
  /// 走 remove_account 的完整清理（关视图、删隔离数据）再删服务定义。
  pub async fn remove_custom_site(
    &self,
    app: &AppHandle,
    def_id: String,
    delete_accounts: bool,
  ) -> Result<ManagerSnapshot, String> {
    let pid = ProviderId::custom(&def_id);
    let keys: Vec<AccountKey> = {
      let locked = self.inner.lock().await;
      locked
        .store
        .accounts
        .iter()
        .filter(|a| a.provider_id == pid)
        .map(|a| AccountKey {
          provider_id: a.provider_id.clone(),
          uuid: a.uuid.clone(),
        })
        .collect()
    };
    if !keys.is_empty() && !delete_accounts {
      return Err(format!(
        "这个服务下还有 {} 个账号，先删除账号再删除服务，或在删除确认里选择连账号一起删除",
        keys.len()
      ));
    }
    for key in &keys {
      self
        .remove_account(app, key.provider_id.as_str(), &key.uuid)
        .await?;
    }
    let mut locked = self.inner.lock().await;
    locked.custom_sites.retain(|d| d.id != def_id);
    self.reregister_custom_sites(&locked);
    self.save_custom_sites_file(&locked);
    if locked.selected_provider_id == pid {
      locked.selected_provider_id = ProviderId::muse();
    }
    Ok(Self::snapshot_from_locked(&locked))
  }

  fn load_chat_index_file(
    app_data_dir: &std::path::Path,
  ) -> HashMap<AccountKey, ChatIndexEntry> {
    let mut map = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(Self::chat_index_path(app_data_dir)) {
      if let Ok(records) = serde_json::from_str::<Vec<ChatIndexRecord>>(&text) {
        for r in records {
          if let Some(pid) = ProviderId::parse(&r.provider) {
            map.insert(
              AccountKey {
                provider_id: pid,
                uuid: r.uuid,
              },
              ChatIndexEntry {
                items: r.items,
                updated_at_ms: r.updated_at_ms,
              },
            );
          }
        }
      }
    }
    map
  }

  fn save_chat_index_locked(locked: &InnerState) {
    let records: Vec<ChatIndexRecord> = locked
      .chat_index
      .iter()
      .map(|(k, e)| ChatIndexRecord {
        provider: k.provider_id.as_str().to_string(),
        uuid: k.uuid.clone(),
        updated_at_ms: e.updated_at_ms,
        items: e.items.clone(),
      })
      .collect();
    if let Ok(text) = serde_json::to_string(&records) {
      let path = Self::chat_index_path(&locked.app_data_dir);
      let tmp = path.with_extension("json.tmp");
      if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
      }
    }
  }

  async fn stash_chat_index(&self, key: &AccountKey, items: Vec<ChatSearchItem>) {
    let mut locked = self.inner.lock().await;
    locked.chat_index.insert(
      key.clone(),
      ChatIndexEntry {
        items,
        updated_at_ms: now_ms(),
      },
    );
    Self::save_chat_index_locked(&locked);
  }

  /// 全局最近会话：只读本地索引（不现拉），按更新时间倒序。
  pub async fn get_recent_chats(&self, limit: usize) -> Vec<GlobalChatHit> {
    let locked = self.inner.lock().await;
    let mut hits: Vec<GlobalChatHit> = Vec::new();
    for (key, entry) in locked.chat_index.iter() {
      let alias = locked
        .store
        .accounts
        .iter()
        .find(|a| a.provider_id == key.provider_id && a.uuid == key.uuid)
        .map(|a| a.alias.clone())
        .unwrap_or_default();
      if alias.is_empty() {
        continue;
      }
      for item in &entry.items {
        hits.push(GlobalChatHit {
          uuid: key.uuid.clone(),
          alias: alias.clone(),
          session_id: item.id.clone(),
          title: if item.title.trim().is_empty() {
            "（无标题会话）".to_string()
          } else {
            item.title.clone()
          },
          preview: item.preview.clone(),
          updated_at: item.updated.clone(),
        });
      }
    }
    hits.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    hits.truncate(limit.clamp(1, 100));
    hits
  }

  /// 全局聊天搜索：逐个 Muse 账号拉会话列表，按标题/预览匹配关键词。
  /// 活视图账号先搜（快），冷账号逐个临时加载（慢），结果按更新时间倒序。
  #[cfg(not(desktop))]
  pub async fn search_global_chats(
    self: &Arc<Self>,
    _app: &AppHandle,
    _query: &str,
  ) -> Result<GlobalSearchResult, String> {
    // 移动端 v1 不做全局聊天搜索（无瞬态探针视图）。
    Ok(GlobalSearchResult {
      results: Vec::new(),
      searched_count: 0,
      cached_count: 0,
      failed_aliases: Vec::new(),
    })
  }

  #[cfg(desktop)]
  pub async fn search_global_chats(
    self: &Arc<Self>,
    app: &AppHandle,
    query: &str,
  ) -> Result<GlobalSearchResult, String> {
    {
      let mut locked = self.inner.lock().await;
      if locked.chat_search_running {
        return Err("上一次搜索还在进行中".to_string());
      }
      locked.chat_search_running = true;
    }
    let result = self.search_global_chats_inner(app, query).await;
    let mut locked = self.inner.lock().await;
    locked.chat_search_running = false;
    result
  }

  #[cfg(desktop)]
  async fn search_global_chats_inner(
    self: &Arc<Self>,
    app: &AppHandle,
    query: &str,
  ) -> Result<GlobalSearchResult, String> {
    let q = query.trim().to_lowercase();
    // 有索引的账号走本地缓存（瞬间出结果），没索引的才现拉并顺手入索引。
    let (cached, live) = {
      let locked = self.inner.lock().await;
      let mut cached: Vec<(AccountRecord, Vec<ChatSearchItem>)> = Vec::new();
      let mut live: Vec<AccountRecord> = Vec::new();
      for a in locked.store.accounts.iter() {
        if a.provider_id != ProviderId::muse() {
          continue;
        }
        let k = AccountKey {
          provider_id: a.provider_id.clone(),
          uuid: a.uuid.clone(),
        };
        if locked.store.pending_cleanup.contains(&k) {
          continue;
        }
        match locked.chat_index.get(&k) {
          Some(entry) => cached.push((a.clone(), entry.items.clone())),
          None => live.push(a.clone()),
        }
      }
      (cached, live)
    };

    fn push_matches(
      results: &mut Vec<GlobalChatHit>,
      account: &AccountRecord,
      items: Vec<ChatSearchItem>,
      q: &str,
    ) {
      for item in items {
        let title_l = item.title.to_lowercase();
        let preview_l = item.preview.to_lowercase();
        if q.is_empty() || title_l.contains(q) || preview_l.contains(q) {
          results.push(GlobalChatHit {
            uuid: account.uuid.clone(),
            alias: account.alias.clone(),
            session_id: item.id,
            title: if item.title.trim().is_empty() {
              "（无标题会话）".to_string()
            } else {
              item.title
            },
            preview: item.preview,
            updated_at: item.updated,
          });
        }
      }
    }

    let mut results: Vec<GlobalChatHit> = Vec::new();
    let mut searched_count = 0usize;
    let mut cached_count = 0usize;
    let mut failed_aliases: Vec<String> = Vec::new();

    for (account, items) in &cached {
      searched_count += 1;
      cached_count += 1;
      push_matches(&mut results, account, items.clone(), &q);
    }
    for account in &live {
      match self.search_one_account(app, account).await {
        Some(payload) if payload.ok => {
          searched_count += 1;
          let key = AccountKey {
            provider_id: account.provider_id.clone(),
            uuid: account.uuid.clone(),
          };
          self.stash_chat_index(&key, payload.items.clone()).await;
          push_matches(&mut results, account, payload.items, &q);
        }
        _ => failed_aliases.push(account.alias.clone()),
      }
    }
    results.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    results.truncate(100);
    Ok(GlobalSearchResult {
      results,
      searched_count,
      cached_count,
      failed_aliases,
    })
  }

  /// 打开一条全局搜索结果：切到该账号，再把它的视图导航到会话页。
  /// 导航延迟执行并校验前台账号未变，避免与切号自身的首屏加载抢方向。
  pub async fn open_global_chat(
    self: &Arc<Self>,
    app: &AppHandle,
    raw_provider: &str,
    raw_uuid: &str,
    session_id: &str,
  ) -> Result<ManagerSnapshot, String> {
    let snapshot = self.switch_account(app, raw_provider, raw_uuid).await?;
    let provider_id =
      ProviderId::parse(raw_provider).ok_or_else(|| "无效的服务标识".to_string())?;
    let key = AccountKey {
      provider_id: provider_id.clone(),
      uuid: raw_uuid.to_string(),
    };
    let url = format!("https://muse.ai/chat/{session_id}");
    let mgr = Arc::clone(self);
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
      tokio::time::sleep(std::time::Duration::from_millis(900)).await;
      let label = {
        let locked = mgr.inner.lock().await;
        let is_active =
          locked.active_slot.as_ref().map(|s| &s.account_key) == Some(&key);
        if is_active {
          #[cfg(desktop)]
          {
            locked.warm_pool.get(&key).map(|e| e.webview_label.clone())
          }
          #[cfg(not(desktop))]
          {
            locked
              .active_slot
              .as_ref()
              .map(|s| format!("account-{}", s.view_instance_id))
          }
        } else {
          None
        }
      };
      if let Some(label) = label {
        if let Some(wv) = app2.get_webview(&label) {
          if let Ok(u) = Url::parse(&url) {
            let _ = wv.navigate(u);
          }
        }
      }
    });
    Ok(snapshot)
  }

  fn is_view_instance_valid(locked: &InnerState, key: &AccountKey, view_instance_id: u64) -> bool {
    #[cfg(desktop)]
    {
      locked
        .warm_pool
        .get(key)
        .map(|e| e.view_instance_id == view_instance_id)
        .unwrap_or(false)
        || locked
          .transient_probes
          .contains(&(key.clone(), view_instance_id))
    }
    #[cfg(not(desktop))]
    {
      locked
        .active_slot
        .as_ref()
        .map(|s| &s.account_key == key && s.view_instance_id == view_instance_id)
        .unwrap_or(false)
    }
  }

  /// 查询系统通知授权状态：authorized / provisional / denied /
  /// not_determined / unknown。旧实现从不查状态：未授权时投递被系统
  /// 静默丢弃、且失败无任何回执，是通知「发了却不到」的根源。
  pub async fn notification_auth_status(app: &AppHandle) -> String {
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let tx = std::sync::Mutex::new(Some(tx));
    let _ = app.run_on_main_thread(move || {
      use objc2_user_notifications::{
        UNAuthorizationStatus, UNNotificationSettings, UNUserNotificationCenter,
      };
      let center = UNUserNotificationCenter::currentNotificationCenter();
      let block = block2::RcBlock::new(
        move |settings: std::ptr::NonNull<UNNotificationSettings>| {
          let status = unsafe { settings.as_ref().authorizationStatus() };
          let label = if status == UNAuthorizationStatus::Authorized {
            "authorized"
          } else if status == UNAuthorizationStatus::Provisional
            || status == UNAuthorizationStatus::Ephemeral
          {
            "provisional"
          } else if status == UNAuthorizationStatus::Denied {
            "denied"
          } else if status == UNAuthorizationStatus::NotDetermined {
            "not_determined"
          } else {
            "unknown"
          };
          if let Ok(mut slot) = tx.lock() {
            if let Some(tx) = slot.take() {
              let _ = tx.send(label.to_string());
            }
          }
        },
      );
      center.getNotificationSettingsWithCompletionHandler(&block);
    });
    rx.await.unwrap_or_else(|_| "unknown".to_string())
  }

  /// 请求系统通知授权，返回（是否同意，失败原因）。仅在状态为
  /// not_determined 时调用才有意义（系统只在未决定时弹窗）；
  /// 无弹窗直接拒绝时，原因里带上系统的错误原文，便于定位。
  pub async fn request_notification_authorization(app: &AppHandle) -> (bool, Option<String>) {
    let (tx, rx) = tokio::sync::oneshot::channel::<(bool, Option<String>)>();
    let tx = std::sync::Mutex::new(Some(tx));
    let _ = app.run_on_main_thread(move || {
      use objc2_user_notifications::{UNAuthorizationOptions, UNUserNotificationCenter};
      let center = UNUserNotificationCenter::currentNotificationCenter();
      let block = block2::RcBlock::new(
        move |granted: objc2::runtime::Bool, err: *mut objc2_foundation::NSError| {
          let err_text = if err.is_null() {
            None
          } else {
            Some(unsafe {
              let e = &*err;
              format!("{}（code {}）", e.localizedDescription(), e.code())
            })
          };
          if let Ok(mut slot) = tx.lock() {
            if let Some(tx) = slot.take() {
              let _ = tx.send((granted.as_bool(), err_text));
            }
          }
        },
      );
      center.requestAuthorizationWithOptions_completionHandler(
        UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound | UNAuthorizationOptions::Badge,
        &block,
      );
    });
    rx.await.unwrap_or((false, None))
  }

  /// 启动时处理通知授权：未决定则趁应用在前台申请一次（弹窗可见）；
  /// 已被系统拒绝则在界面提示条里指明去向（不覆盖已有提示）。
  pub async fn ensure_notification_authorization(self: &Arc<Self>, app: &AppHandle) {
    match Self::notification_auth_status(app).await.as_str() {
      "not_determined" => {
        let (granted, err) = Self::request_notification_authorization(app).await;
        if !granted {
          eprintln!("[notify] 启动时申请授权未获同意: {err:?}");
        }
      }
      "denied" => {
        let snap = {
          let mut locked = self.inner.lock().await;
          if locked.notice.is_some() {
            None
          } else {
            locked.notice = Some(
              "系统通知已被关闭，审批 / 完成提醒弹不出来。请到 系统设置 → 通知 → 叠号 中开启，或点左下角「通知」发一条测试通知确认。"
                .to_string(),
            );
            Some(Self::snapshot_from_locked(&locked))
          }
        };
        if let Some(snap) = snap {
          self.emit_snapshot(app, &snap);
        }
      }
      _ => {}
    }
  }

  /// 发送一条测试通知（供「通知」面板验证整条投递链路），返回给面板
  /// 展示的结果说明。新式授权被无弹窗拒绝时，把系统错误原文带出来，
  /// 并自动改走旧式通道投递一条，一次定位问题出在哪一层。
  pub async fn send_test_notification(app: &AppHandle) -> Result<String, String> {
    const TEST_TITLE: &str = "叠号 · 测试通知";
    // 带唯一标记：内容完全相同的通知重复投递时系统不再弹横幅，
    // 测试按钮要能反复验证就必须让每条都不一样。
    let test_body = format!(
      "能看到这条通知，说明审批与完成提醒可以正常送达。（#{:05}）",
      now_ms() % 100_000
    );
    let test_body: &str = &test_body;
    #[cfg(target_os = "ios")]
    const TEST_OK_MSG: &str = "测试通知已发出，请看屏幕顶部横幅，或下拉打开通知中心确认。";
    #[cfg(not(target_os = "ios"))]
    const TEST_OK_MSG: &str = "测试通知已发出，请看屏幕右上角或打开通知中心确认。";
    match Self::notification_auth_status(app).await.as_str() {
      "denied" => Err(
        "系统通知已被关闭，请先到 系统设置 → 通知 → 叠号 中开启，再回来测试。".to_string(),
      ),
      "not_determined" => {
        let (granted, err) = Self::request_notification_authorization(app).await;
        if granted {
          Self::notify(app, TEST_TITLE, test_body, Some("maam-test".to_string()));
          Ok(TEST_OK_MSG.to_string())
        } else {
          let reason = err.unwrap_or_else(|| "无错误信息".to_string());
          // macOS：旧式通道作兜底；iOS 没有 NSUserNotificationCenter，
          // 只报授权失败原因，不走兜底。
          #[cfg(target_os = "macos")]
          {
            let (t, b) = (TEST_TITLE.to_string(), test_body.to_string());
            let _ = app.run_on_main_thread(move || Self::post_notification_legacy(&t, &b));
            Ok(format!(
              "新式授权被系统无弹窗拒绝：{reason}。已改用旧式通道投递一条测试通知，请看通知中心是否出现；若系统设置 → 通知 里现在能搜到「叠号」，说明旧通道登记成功。"
            ))
          }
          #[cfg(not(target_os = "macos"))]
          {
            Ok(format!(
              "新式授权被系统拒绝：{reason}。请到系统设置里为叠号开启通知权限后重试。"
            ))
          }
        }
      }
      _ => {
        Self::notify(app, TEST_TITLE, test_body, Some("maam-test".to_string()));
        Ok(TEST_OK_MSG.to_string())
      }
    }
  }

  /// 延迟 5 秒的测试通知：用系统定时 trigger 投递，点完可以锁屏 /
  /// 切到别的 App / 回到桌面，5 秒后照样送到——专门验证后台与
  /// 锁屏场景的通知机制（立即版只能测前台）。授权处理与立即版一致。
  pub async fn send_test_notification_delayed(app: &AppHandle) -> Result<String, String> {
    const TEST_TITLE: &str = "叠号 · 延迟测试通知";
    let test_body = format!(
      "这条是延迟 5 秒发出的测试通知，能看到说明后台 / 锁屏投递也正常。（#{:05}）",
      now_ms() % 100_000
    );
    match Self::notification_auth_status(app).await.as_str() {
      "denied" => Err(
        "系统通知已被关闭，请先到 系统设置 → 通知 → 叠号 中开启，再回来测试。".to_string(),
      ),
      "not_determined" => {
        let (granted, err) = Self::request_notification_authorization(app).await;
        if !granted {
          let reason = err.unwrap_or_else(|| "无错误信息".to_string());
          return Ok(format!(
            "通知授权被系统拒绝：{reason}。请到系统设置里为叠号开启通知权限后重试。"
          ));
        }
        Self::schedule_delayed_test(app, TEST_TITLE, &test_body);
        Ok("已安排：5 秒后发出。现在可以锁屏或切到别的 App，它照样会到。".to_string())
      }
      _ => {
        Self::schedule_delayed_test(app, TEST_TITLE, &test_body);
        Ok("已安排：5 秒后发出。现在可以锁屏或切到别的 App，它照样会到。".to_string())
      }
    }
  }

  fn schedule_delayed_test(app: &AppHandle, title: &str, body: &str) {
    use objc2_user_notifications::UNTimeIntervalNotificationTrigger;
    let app = app.clone();
    let title = title.to_string();
    let body = body.to_string();
    let _ = app.run_on_main_thread(move || {
      let trigger = UNTimeIntervalNotificationTrigger::triggerWithTimeInterval_repeats(5.0, false);
      Self::post_notification_with_trigger(
        &title,
        &body,
        Some("maam-test"),
        Some(&trigger),
      );
    });
  }

  /// 真正向通知中心投递一条通知（须在主线程调用）。带完成回执：
  /// 失败写 stderr，不再像旧实现那样传 None 把错误吞掉。
  /// trigger 为 None 时立即投递；带 UNTimeIntervalNotificationTrigger
  /// 时由系统定时投递（App 被挂起也照常送达）。
  fn post_notification(title: &str, body: &str, thread: Option<&str>) {
    Self::post_notification_with_trigger(title, body, thread, None);
  }

  fn post_notification_with_trigger(
    title: &str,
    body: &str,
    thread: Option<&str>,
    trigger: Option<&objc2_user_notifications::UNNotificationTrigger>,
  ) {
    use objc2_foundation::NSString;
    use objc2_user_notifications::{
      UNMutableNotificationContent, UNNotificationRequest, UNNotificationSound,
      UNUserNotificationCenter,
    };
    let center = UNUserNotificationCenter::currentNotificationCenter();
    let content = UNMutableNotificationContent::new();
    content.setTitle(&NSString::from_str(title));
    content.setBody(&NSString::from_str(body));
    content.setSound(Some(&UNNotificationSound::defaultSound()));
    if let Some(thread) = thread {
      content.setThreadIdentifier(&NSString::from_str(thread));
    }
    let identifier = NSString::from_str(&format!("maam-{}", now_ms()));
    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
      &identifier,
      &content,
      trigger,
    );
    let err_block = block2::RcBlock::new(move |err: *mut objc2_foundation::NSError| {
      if !err.is_null() {
        UN_DELIVERY_BROKEN.store(true, Ordering::Relaxed);
        let desc = unsafe {
          err
            .as_ref()
            .map(|e| e.localizedDescription().to_string())
            .unwrap_or_default()
        };
        eprintln!("[notify] UN 通道投递失败: {desc}");
      }
    });
    center.addNotificationRequest_withCompletionHandler(&request, Some(&err_block));
  }

  /// 旧式通知通道（NSUserNotificationCenter）：macOS 专属 API，
  /// iOS 上不存在——本函数及调用点只在 macOS 编译。
  /// 新式 UNUserNotificationCenter 对未在通知中心登记过的应用会无弹窗
  /// 直接拒绝授权（实测本应用即如此），旧通道的登记与投递路径不同，
  /// 作为兜底。须在主线程调用。
  #[cfg(target_os = "macos")]
  #[allow(deprecated)]
  fn post_notification_legacy(title: &str, body: &str) {
    use objc2_foundation::{
      NSUserNotification, NSUserNotificationCenter, NSUserNotificationDefaultSoundName, NSString,
    };
    let center = NSUserNotificationCenter::defaultUserNotificationCenter();
    // 同标题的旧通知先撤下再投新的：同一账号再次等审批这类重复事件，
    // 标题正文与上一条完全相同，若旧的还留在通知中心，新的会被系统
    // 静默堆叠、不再弹横幅，看起来就像「一直不通知」。
    let delivered = center.deliveredNotifications();
    for i in 0..delivered.count() {
      let old = delivered.objectAtIndex(i);
      if old.title().map(|t| t.to_string()).as_deref() == Some(title) {
        center.removeDeliveredNotification(&old);
      }
    }
    let notification = NSUserNotification::new();
    notification.setTitle(Some(&NSString::from_str(title)));
    notification.setInformativeText(Some(&NSString::from_str(body)));
    notification.setSoundName(Some(unsafe { NSUserNotificationDefaultSoundName }));
    center.deliverNotification(&notification);
  }

  /// 发送系统通知（状态跃迁时调用，调用方负责去重）。
  /// macOS：v0.10.1 起旧式通道（NSUserNotificationCenter）优先——新式
  /// 通道在本应用（ad-hoc 签名、无 willPresent 委托）上投递虽不报错，
  /// 却会被系统静默收纳进通知中心——应用在前台时不弹横幅、不响声音
  /// （v0.10.0 实测）；旧通道在前台同样弹横幅带默认提示音（v0.6.4
  /// 实测），且自带同标题去堆叠。新式通道只保留给「通知」面板查授权
  /// 状态与测试分支。
  /// iOS：没有 NSUserNotificationCenter，走新式 UNUserNotificationCenter
  /// 路径（post_notification）。
  fn notify(app: &AppHandle, title: &str, body: &str, thread: Option<String>) {
    let app = app.clone();
    let title = title.to_string();
    let body = body.to_string();
    #[cfg(target_os = "macos")]
    let _ = thread;
    tauri::async_runtime::spawn(async move {
      #[cfg(target_os = "macos")]
      let _ = app.run_on_main_thread(move || {
        Self::post_notification_legacy(&title, &body);
      });
      #[cfg(not(target_os = "macos"))]
      let _ = app.run_on_main_thread(move || {
        Self::post_notification(&title, &body, thread.as_deref());
      });
    });
  }

  async fn apply_logged_out_state(
    &self,
    app: &AppHandle,
    key: AccountKey,
    view_instance_id: u64,
  ) {
    let mut login_expired_notice: Option<String> = None;
    let snap_opt = {
      let mut locked = self.inner.lock().await;
      if !Self::is_view_instance_valid(&locked, &key, view_instance_id) {
        return;
      }

      let Some(target) = locked
        .store
        .accounts
        .iter_mut()
        .find(|a| a.provider_id == key.provider_id && a.uuid == key.uuid)
      else {
        return;
      };

      let was_authenticated = target.auth_state == AuthState::Authenticated;
      let alias_for_notice = target.alias.clone();

      if target.auth_state == AuthState::LoggedOut
        && target.quota_detail.is_none()
        && target.quota_text.is_none()
        && target.quota_percent.is_none()
      {
        return;
      }

      if was_authenticated {
        login_expired_notice = Some(alias_for_notice.clone());
      }

      target.auth_state = AuthState::LoggedOut;
      target.quota_detail = None;
      target.quota_text = None;
      target.quota_percent = None;

      if save_store_atomic(&locked.store_path, &locked.store).is_err() {
        return;
      }

      Some(Self::snapshot_from_locked(&locked))
    };

    if let Some(snap) = snap_opt {
      self.emit_snapshot(app, &snap);
    }
    if let Some(alias) = login_expired_notice {
      Self::notify(
        app,
        "登录已过期",
        &format!("账号「{alias}」的登录已失效，打开该账号即可重新登录"),
        Some(format!("account-{}", key.uuid)),
      );
    }
  }

  #[allow(clippy::too_many_arguments)]
  async fn apply_detected_metadata(
    &self,
    app: &AppHandle,
    key: AccountKey,
    view_instance_id: u64,
    identity_opt: Option<String>,
    avatar_opt: Option<String>,
    quota_text_opt: Option<String>,
    quota_pct_opt: Option<u8>,
    quota_detail_opt: Option<QuotaDetail>,
  ) {
    let snap_opt = {
      let mut locked = self.inner.lock().await;
      if !Self::is_view_instance_valid(&locked, &key, view_instance_id) {
        return;
      }

      // 抓取自检：本次探测是否带回了真实额度（详情或非占位文本）。
      let got_quota = quota_detail_opt.is_some()
        || quota_text_opt
          .as_ref()
          .map(|t| {
            let c = t.trim();
            !c.is_empty() && c != "额度充足" && c != "正在同步额度…"
          })
          .unwrap_or(false);
      if key.provider_id != ProviderId::glados() {
        if got_quota {
          locked.quota_miss.remove(&key);
        } else {
          let n = locked.quota_miss.entry(key.clone()).or_insert(0);
          *n = (*n + 1).min(10);
        }
      }

      let Some(target) = locked
        .store
        .accounts
        .iter_mut()
        .find(|a| a.provider_id == key.provider_id && a.uuid == key.uuid)
      else {
        return;
      };

      let prev_used_percent = target
        .quota_detail
        .as_ref()
        .and_then(|d| d.plan_used_percent);
      let mut changed = false;
      let mut alias_updated = None;
      let mut quota_notice: Option<(&'static str, String)> = None;

      if target.auth_state != AuthState::Authenticated {
        target.auth_state = AuthState::Authenticated;
        changed = true;
      }

      if target.auto_alias {
        if let Some(raw_id) = identity_opt {
          let cleaned = raw_id.trim();
          if !cleaned.is_empty() && cleaned.len() <= 80 {
            target.alias = cleaned.to_string();
            target.auto_alias = false;
            alias_updated = Some(cleaned.to_string());
            changed = true;
          }
        }
      }

      if let Some(av) = avatar_opt {
        if av.starts_with("data:image/") && av.len() < 80_000 && target.avatar_url.as_ref() != Some(&av) {
          target.avatar_url = Some(av);
          changed = true;
        }
      }

      if let Some(detail) = quota_detail_opt {
        if target.quota_detail.as_ref() != Some(&detail) {
          target.quota_detail = Some(detail);
          changed = true;
        }
      }

      if changed {
        if let (Some(prev), Some(detail)) = (
          prev_used_percent,
          target.quota_detail.as_ref(),
        ) {
          if let Some(new_used) = detail.plan_used_percent {
            if prev < 100 && new_used >= 100 {
              quota_notice = Some((
                "额度已用尽",
                format!("账号「{}」的额度已用尽，可切换到其他账号继续使用", target.alias),
              ));
            } else if prev >= 85 && new_used <= 20 {
              quota_notice = Some((
                "额度已重置",
                format!("账号「{}」的额度已重置（已用 {new_used}%）", target.alias),
              ));
            }
          }
        }
      }

      if let Some(qt) = quota_text_opt {
        let cleaned_qt = qt.trim();
        if !cleaned_qt.is_empty() && cleaned_qt.len() <= 60 {
          let is_placeholder = cleaned_qt == "额度充足" || cleaned_qt == "正在同步额度…";
          let should_overwrite = match (&target.quota_text, is_placeholder) {
            (Some(existing), true) if existing != "额度充足" && existing != "正在同步额度…" => false,
            (Some(existing), _) if existing == cleaned_qt && target.quota_percent == quota_pct_opt => false,
            _ => true,
          };
          if should_overwrite {
            target.quota_text = Some(cleaned_qt.to_string());
            target.quota_percent = quota_pct_opt;
            changed = true;
          }
        }
      }

      if got_quota && changed {
        target.quota_synced_at_ms = Some(now_ms());
      }

      if !changed {
        return;
      }

      if save_store_atomic(&locked.store_path, &locked.store).is_err() {
        return;
      }

      if let Some(new_alias) = alias_updated {
        let is_fg = locked
          .active_slot
          .as_ref()
          .map(|s| s.committed && s.account_key == key)
          .unwrap_or(false);
        if is_fg {
          let title = format!(
            "{} · {}",
            get_provider(&key.provider_id).info.short_name,
            new_alias
          );
          #[cfg(desktop)]
          if let Some(main_win) = app.get_window("main") {
            let _ = main_win.set_title(&title);
          }
        }
      }

      (Self::snapshot_from_locked(&locked), quota_notice)
    };

    let (snap, quota_notice) = snap_opt;
    self.emit_snapshot(app, &snap);
    if let Some((title, body)) = quota_notice {
      Self::notify(app, title, &body, Some(format!("account-{}", key.uuid)));
    }
  }
}

struct DesktopProbeResult {
  is_auth: bool,
  logged_out: bool,
  typed: String,
  email: String,
  avatar: String,
  quota_text: String,
  quota_pct: Option<u8>,
  quota_detail: Option<QuotaDetail>,
  pending_hotkey: Option<u8>,
  session_state: String,
  pending_detail: String,
  page_error: bool,
}
