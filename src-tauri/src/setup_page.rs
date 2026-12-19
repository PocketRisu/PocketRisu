use crate::config::DEFAULT_BACKEND_URL;

/// Renders the self-contained Backend Setup & Diagnostics page served at `/__desktop/setup`.
///
/// The page has zero external network dependencies so it always loads cleanly even when
/// offline or when the configured PocketRisu backend is unreachable.
pub fn render_setup_page(app_version: &str, csp_nonce: &str) -> String {
    let default_url_json = serde_json::to_string(DEFAULT_BACKEND_URL)
        .unwrap_or_else(|_| "\"http://127.0.0.1:6001\"".to_string())
        .replace('<', "\\u003c");
    let version_escaped = escape_html(app_version);
    let nonce_escaped = escape_html(csp_nonce);

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1.0" />
  <title>PocketRisu — Backend Setup</title>
  <style>
    :root {{
      color-scheme: dark;
      --bg: #111318;
      --panel: #1a1d24;
      --panel-alt: #222631;
      --border: #303645;
      --text: #eef1f7;
      --muted: #9aa3b5;
      --accent: #5b8def;
      --accent-hover: #4a7ce0;
      --ok: #34d399;
      --ok-bg: rgba(52, 211, 153, 0.12);
      --warn: #fbbf24;
      --warn-bg: rgba(251, 191, 36, 0.12);
      --err: #f87171;
      --err-bg: rgba(248, 113, 113, 0.12);
      font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    }}
    * {{ box-sizing: border-box; }}
    body {{
      margin: 0;
      min-height: 100vh;
      background: radial-gradient(circle at top, #1b2232 0%, var(--bg) 55%);
      color: var(--text);
      display: flex;
      align-items: center;
      justify-content: center;
      padding:
        max(16px, env(safe-area-inset-top))
        max(16px, env(safe-area-inset-right))
        max(16px, env(safe-area-inset-bottom))
        max(16px, env(safe-area-inset-left));
    }}
    .card {{
      width: 100%;
      max-width: 660px;
      background: var(--panel);
      border: 1px solid var(--border);
      border-radius: 14px;
      padding: 28px;
      box-shadow: 0 20px 60px rgba(0, 0, 0, 0.45);
    }}
    .header {{
      display: flex;
      align-items: baseline;
      justify-content: space-between;
      gap: 12px;
      margin-bottom: 8px;
    }}
    h1 {{
      margin: 0;
      font-size: 1.35rem;
      font-weight: 650;
      letter-spacing: -0.01em;
    }}
    .version {{
      font-size: 0.8rem;
      color: var(--muted);
      background: var(--panel-alt);
      border: 1px solid var(--border);
      padding: 2px 8px;
      border-radius: 999px;
    }}
    .subtitle {{
      margin: 0 0 20px 0;
      color: var(--muted);
      font-size: 0.92rem;
      line-height: 1.5;
    }}
    .status-box {{
      border: 1px solid var(--border);
      background: var(--panel-alt);
      border-radius: 10px;
      padding: 14px 16px;
      margin-bottom: 20px;
    }}
    .status-box.ok {{ border-color: rgba(52, 211, 153, 0.45); background: var(--ok-bg); }}
    .status-box.warn {{ border-color: rgba(251, 191, 36, 0.45); background: var(--warn-bg); }}
    .status-box.err {{ border-color: rgba(248, 113, 113, 0.45); background: var(--err-bg); }}
    .status-row {{
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 8px;
      margin-bottom: 6px;
    }}
    .badge {{
      font-size: 0.8rem;
      font-weight: 650;
      text-transform: uppercase;
      letter-spacing: 0.04em;
    }}
    .status-box.ok .badge {{ color: var(--ok); }}
    .status-box.warn .badge {{ color: var(--warn); }}
    .status-box.err .badge {{ color: var(--err); }}
    .meta {{
      font-size: 0.8rem;
      color: var(--muted);
    }}
    .detail {{
      margin: 0;
      font-size: 0.9rem;
      line-height: 1.5;
      color: var(--text);
      word-break: break-word;
    }}
    label {{
      display: block;
      font-size: 0.85rem;
      font-weight: 600;
      margin-bottom: 8px;
    }}
    input[type="url"], input[type="password"] {{
      width: 100%;
      padding: 11px 13px;
      border-radius: 8px;
      border: 1px solid var(--border);
      background: #12151c;
      color: var(--text);
      font-size: 16px;
      outline: none;
    }}
    input[type="url"]:focus, input[type="password"]:focus {{
      border-color: var(--accent);
      box-shadow: 0 0 0 2px rgba(91, 141, 239, 0.25);
    }}
    .hint {{
      margin: 7px 0 0 0;
      font-size: 0.82rem;
      color: var(--muted);
    }}
    .actions {{
      display: flex;
      flex-wrap: wrap;
      gap: 10px;
      margin-top: 18px;
    }}
    button {{
      appearance: none;
      border: 1px solid var(--border);
      background: var(--panel-alt);
      color: var(--text);
      border-radius: 8px;
      padding: 9px 15px;
      font-size: 0.9rem;
      font-weight: 550;
      cursor: pointer;
      transition: background 0.12s ease, border-color 0.12s ease, opacity 0.12s ease;
    }}
    button:hover:not(:disabled) {{
      background: #2b3140;
      border-color: #465066;
    }}
    button.primary {{
      background: var(--accent);
      border-color: var(--accent);
      color: #ffffff;
    }}
    button.primary:hover:not(:disabled) {{
      background: var(--accent-hover);
      border-color: var(--accent-hover);
    }}
    button:disabled {{
      opacity: 0.55;
      cursor: not-allowed;
    }}
    .guide {{
      margin-top: 22px;
      padding-top: 18px;
      border-top: 1px solid var(--border);
      font-size: 0.84rem;
      color: var(--muted);
      line-height: 1.55;
    }}
    .guide strong {{ color: var(--text); }}
    code {{
      font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
      font-size: 0.82rem;
      background: #12151c;
      border: 1px solid var(--border);
      border-radius: 5px;
      padding: 1px 6px;
      color: #d6e4ff;
    }}
    .guide ul {{
      margin: 8px 0 0 0;
      padding-left: 18px;
    }}
    .guide li {{ margin-bottom: 6px; }}
    @media (max-width: 520px) {{
      .card {{
        padding: 20px 18px;
      }}
      .actions button {{
        flex: 1 1 100%;
        padding: 11px 15px;
      }}
    }}
  </style>
</head>
<body>
  <main class="card">
    <div class="header">
      <h1>PocketRisu</h1>
      <span class="version">v{version_escaped}</span>
    </div>
    <p class="subtitle">
      Connect this PocketRisu app to your self-hosted PocketRisu backend server.
      Your authentication, password, assets, and SQLite data remain on your server.
    </p>

    <section id="env-warning" class="status-box warn" hidden>
      <div class="status-row">
        <span class="badge">Environment Override Warning</span>
      </div>
      <p id="env-warning-detail" class="detail"></p>
    </section>

    <section id="status-box" class="status-box" aria-live="polite">
      <div class="status-row">
        <span id="status-badge" class="badge">Checking backend…</span>
        <span id="status-meta" class="meta"></span>
      </div>
      <p id="status-detail" class="detail">Probing configured PocketRisu backend…</p>
    </section>

    <form id="backend-form">
      <label for="backend-url">Self-hosted PocketRisu backend URL</label>
      <input
        id="backend-url"
        name="backendUrl"
        type="url"
        placeholder="http://127.0.0.1:6001"
        autocomplete="off"
        spellcheck="false"
        required
      />
      <p class="hint" id="config-source-hint"></p>
      <div id="headless-auth" hidden>
        <label for="headless-token">Desktop control token</label>
        <input id="headless-token" type="password" autocomplete="off" />
        <p class="hint">Enter the control token supplied by the local bridge host.</p>
      </div>

      <div class="actions">
        <button type="submit" id="btn-save" class="primary">Save &amp; Open PocketRisu</button>
        <button type="button" id="btn-open" hidden>Open Current Server</button>
        <button type="button" id="btn-test">Test Connection</button>
        <button type="button" id="btn-retry">Retry Current</button>
        <button type="button" id="btn-reset">Reset Default</button>
      </div>
    </form>

    <section class="guide">
      <strong>Connecting to your server</strong>
      <ul>
        <li>
          <strong>Same PC (Windows / macOS):</strong> Run <code>pnpm runserver</code> or
          <code>node server/node/server.cjs</code> and use <code>http://127.0.0.1:6001</code>, or run
          Rust <code>pocketrisu-server</code> and use <code>http://127.0.0.1:16177</code>.
        </li>
        <li>
          <strong>Same Wi-Fi / LAN (Android / another PC):</strong> Enter
          <code>http://&lt;server-lan-ip&gt;:6001</code> (shown in Server Settings &rarr; Remote Access).
        </li>
        <li>
          <strong>Outside your network:</strong> Enter your Tailscale HTTPS URL
          (<code>https://&lt;machine&gt;.&lt;tailnet&gt;.ts.net</code>), HTTPS reverse proxy URL, or Quick Tunnel URL.
        </li>
        <li>
          The Rust server <code>pocketrisu-server</code> (<code>pnpm build:rust</code> then
          <code>pnpm runserver:rust</code>) implements the same full API as
          <code>node server/node/server.cjs</code> and works with this app; it listens on
          <code>http://127.0.0.1:16177</code> unless you pass <code>--host</code>/<code>--port</code>.
          Only pre-release Rust prototype builds served just <code>/healthz</code> and static files.
        </li>
      </ul>
    </section>
  </main>

  <script nonce="{nonce_escaped}">
    const DEFAULT_BACKEND_URL = {default_url_json};

    const statusBox = document.getElementById('status-box');
    const statusBadge = document.getElementById('status-badge');
    const statusMeta = document.getElementById('status-meta');
    const statusDetail = document.getElementById('status-detail');
    const envWarning = document.getElementById('env-warning');
    const envWarningDetail = document.getElementById('env-warning-detail');
    const input = document.getElementById('backend-url');
    const headlessAuth = document.getElementById('headless-auth');
    const tokenInput = document.getElementById('headless-token');
    function syncHeadlessAuth() {{
      const hasToken = Boolean(globalThis.__POCKETRISU_SETUP_TOKEN__);
      headlessAuth.hidden = hasToken;
      if (hasToken) {{
        tokenInput.value = '';
      }}
      return hasToken;
    }}
    if (!syncHeadlessAuth()) {{
      const recheckToken = () => {{
        if (syncHeadlessAuth()) {{
          document.removeEventListener('DOMContentLoaded', recheckToken);
          window.removeEventListener('load', recheckToken);
          window.removeEventListener('focus', recheckToken);
          document.removeEventListener('pointerdown', recheckToken, true);
          document.removeEventListener('keydown', recheckToken, true);
        }}
      }};
      document.addEventListener('DOMContentLoaded', recheckToken);
      window.addEventListener('load', recheckToken);
      window.addEventListener('focus', recheckToken);
      document.addEventListener('pointerdown', recheckToken, true);
      document.addEventListener('keydown', recheckToken, true);
      setTimeout(recheckToken, 0);
      setTimeout(recheckToken, 150);
    }}
    const sourceHint = document.getElementById('config-source-hint');
    const form = document.getElementById('backend-form');
    const btnSave = document.getElementById('btn-save');
    const btnOpen = document.getElementById('btn-open');
    const btnTest = document.getElementById('btn-test');
    const btnRetry = document.getElementById('btn-retry');
    const btnReset = document.getElementById('btn-reset');

    let currentTargetOrigin = '';
    let inputDirty = false;
    input.addEventListener('input', () => {{
      inputDirty = true;
    }});

    function setBusy(busy) {{
      btnSave.disabled = busy;
      btnOpen.disabled = busy;
      btnTest.disabled = busy;
      btnRetry.disabled = busy;
      btnReset.disabled = busy;
    }}

    function openBackendOrigin(target) {{
      let safeOrigin = window.location.origin;
      try {{
        const parsed = new URL(String(target || window.location.origin));
        if (
          parsed.protocol === 'http:' &&
          (parsed.hostname === '127.0.0.1' || parsed.hostname === 'localhost')
        ) {{
          safeOrigin = parsed.origin;
        }}
      }} catch (_) {{}}
      window.location.replace(`${{safeOrigin}}/?force_app=1`);
    }}

    function updateOpenButton(statusData) {{
      currentTargetOrigin = statusData.targetOrigin || '';
      const ready = Boolean(statusData.probe && statusData.probe.kind === 'compatible' && currentTargetOrigin);
      btnOpen.hidden = !ready;
    }}

    function renderProbe(probe, urlLabel) {{
      statusBox.className = 'status-box';
      const latency = typeof probe.latencyMs === 'number' ? `${{probe.latencyMs}} ms` : '';
      statusMeta.textContent = [urlLabel, latency].filter(Boolean).join(' · ');
      statusDetail.textContent = probe.detail || '';

      if (probe.kind === 'compatible') {{
        statusBox.classList.add('ok');
        statusBadge.textContent = 'Backend Ready';
      }} else if (probe.kind === 'limited_rust_backend') {{
        statusBox.classList.add('warn');
        statusBadge.textContent = 'Limited Rust Prototype Detected';
      }} else if (probe.kind === 'incompatible') {{
        statusBox.classList.add('warn');
        statusBadge.textContent = `Incompatible Server (HTTP ${{probe.statusCode || '?'}})`;
      }} else {{
        statusBox.classList.add('err');
        statusBadge.textContent = 'Backend Unreachable';
      }}
    }}

    function renderError(message) {{
      statusBox.className = 'status-box err';
      statusBadge.textContent = 'Configuration Error';
      statusMeta.textContent = '';
      statusDetail.textContent = message;
    }}

    function updateSourceHint(statusData) {{
      if (statusData.envOverrideError) {{
        envWarningDetail.textContent = statusData.envOverrideError;
        envWarning.hidden = false;
      }} else {{
        envWarningDetail.textContent = '';
        envWarning.hidden = true;
      }}
      if (statusData.source === 'env') {{
        sourceHint.textContent = 'Active URL came from POCKETRISU_BACKEND_URL. Saving a new URL will switch this session and persist to desktop config.';
      }} else if (statusData.source === 'saved') {{
        sourceHint.textContent = 'Loaded from saved PocketRisu Desktop configuration.';
      }} else {{
        sourceHint.textContent = `Using default local backend URL (${{DEFAULT_BACKEND_URL}}).`;
      }}
    }}

    async function loadStatus(autoOpenIfReady) {{
      syncHeadlessAuth();
      if (autoOpenIfReady) setBusy(true);
      try {{
        const res = await fetch('/__desktop/api/status', {{ cache: 'no-store' }});
        syncHeadlessAuth();
        const data = await res.json();
        if (!inputDirty && !input.value) {{
          input.value = data.backendUrl || DEFAULT_BACKEND_URL;
        }}
        updateSourceHint(data);
        renderProbe(data.probe, data.backendUrl);
        updateOpenButton(data);
        if (autoOpenIfReady && data.probe && data.probe.kind === 'compatible') {{
          openBackendOrigin(data.targetOrigin || window.location.origin);
        }}
      }} catch (err) {{
        renderError(`Failed to query desktop bridge status: ${{err}}`);
      }} finally {{
        if (autoOpenIfReady) setBusy(false);
      }}
    }}

    async function postDesktop(path, payload) {{
      syncHeadlessAuth();
      const res = await fetch(path, {{
        method: 'POST',
        headers: {{
          'content-type': 'application/json',
          'x-desktop-token': globalThis.__POCKETRISU_SETUP_TOKEN__ || tokenInput.value,
        }},
        body: JSON.stringify(payload || {{}}),
      }});
      const data = await res.json().catch(() => ({{}}));
      if (!res.ok) {{
        throw new Error(data.error || `Request failed (HTTP ${{res.status}})`);
      }}
      return data;
    }}

    btnTest.addEventListener('click', async () => {{
      setBusy(true);
      try {{
        const data = await postDesktop('/__desktop/api/probe', {{ backendUrl: input.value }});
        input.value = data.backendUrl;
        renderProbe(data.probe, data.backendUrl);
      }} catch (err) {{
        renderError(err.message || String(err));
      }} finally {{
        setBusy(false);
      }}
    }});

    btnOpen.addEventListener('click', () => {{
      if (currentTargetOrigin) {{
        openBackendOrigin(currentTargetOrigin);
      }}
    }});

    form.addEventListener('submit', async (ev) => {{
      ev.preventDefault();
      setBusy(true);
      try {{
        const data = await postDesktop('/__desktop/api/config', {{ backendUrl: input.value }});
        input.value = data.backendUrl;
        inputDirty = false;
        updateSourceHint(data);
        renderProbe(data.probe, data.backendUrl);
        updateOpenButton(data);
        const target = data.targetOrigin || window.location.origin;
        if (data.probe && data.probe.kind === 'compatible') {{
          openBackendOrigin(target);
        }}
      }} catch (err) {{
        renderError(err.message || String(err));
      }} finally {{
        setBusy(false);
      }}
    }});

    btnRetry.addEventListener('click', () => {{
      loadStatus(true);
    }});

    btnReset.addEventListener('click', async () => {{
      setBusy(true);
      try {{
        const data = await postDesktop('/__desktop/api/reset', {{}});
        input.value = data.backendUrl;
        inputDirty = false;
        updateSourceHint(data);
        renderProbe(data.probe, data.backendUrl);
        updateOpenButton(data);
      }} catch (err) {{
        renderError(err.message || String(err));
      }} finally {{
        setBusy(false);
      }}
    }});

    loadStatus(false);
  </script>
</body>
</html>
"#
    )
}

pub(crate) fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_setup_page_with_async_token_recheck_and_escaped_fields() {
        let html = render_setup_page("1.19.0<test>", "nonce\"123");
        assert!(html.contains("v1.19.0&lt;test&gt;"));
        assert!(html.contains("<script nonce=\"nonce&quot;123\">"));
        assert!(html.contains("function syncHeadlessAuth()"));
        assert!(html.contains("document.addEventListener('DOMContentLoaded', recheckToken)"));
        assert!(html.contains("globalThis.__POCKETRISU_SETUP_TOKEN__"));
    }

    #[test]
    fn escapes_html_and_constrains_open_backend_origin_to_loopback() {
        let html = render_setup_page("1.18.0<script>alert(1)</script>", "nonce\"'><&");
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("v1.18.0&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("<script nonce=\"nonce&quot;&#39;&gt;&lt;&amp;\">"));
        assert!(html.contains("parsed.protocol === 'http:'"));
        assert!(html.contains("parsed.hostname === '127.0.0.1' || parsed.hostname === 'localhost'"));
        assert!(!html.contains("innerHTML"));
    }
}
