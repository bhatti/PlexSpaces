// Shared dashboard layout: header, navigation, footer, auth helpers.
// Include in every dashboard page: <script src="/static/dashboard/layout.js"></script>

(function() {
    'use strict';

    const NAV_ITEMS = [
        { href: '/dashboard', label: 'Overview' },
        { href: '/dashboard/metrics', label: 'All Metrics' },
        { href: '/dashboard/users', label: 'Users & Tenants' },
        { href: '/dashboard/tokens', label: 'API Tokens' },
    ];

    function contextNavItems() {
        const path = window.location.pathname;
        const items = [];
        const nodeMatch = path.match(/^\/dashboard\/node\/([^/]+)/);
        if (nodeMatch) {
            items.push({ href: '/dashboard/metrics/' + encodeURIComponent(decodeURIComponent(nodeMatch[1])), label: 'Node Metrics' });
        }
        const appMatch = path.match(/^\/dashboard\/application\/([^/]+)/);
        if (appMatch) {
            items.push({ href: '/dashboard/metrics/' + encodeURIComponent(decodeURIComponent(appMatch[1])) + '?scope=app', label: 'App Metrics' });
        }
        return items;
    }

    function escapeHtml(value) {
        return String(value ?? '')
            .replace(/&/g, '&amp;')
            .replace(/</g, '&lt;')
            .replace(/>/g, '&gt;')
            .replace(/"/g, '&quot;')
            .replace(/'/g, '&#39;');
    }

    function isActive(href) {
        const path = window.location.pathname;
        if (href === '/dashboard') {
            return path === '/dashboard' || path === '/dashboard/';
        }
        return path.startsWith(href);
    }

    function renderNav() {
        const link = item => {
            const cls = isActive(item.href) ? 'nav-link active' : 'nav-link';
            return `<a href="${item.href}" class="${cls}">${escapeHtml(item.label)}</a>`;
        };
        const context = contextNavItems();
        return `<div class="nav-group"><div class="nav-label">Monitor</div>${NAV_ITEMS.slice(0, 2).map(link).join('')}</div>`
            + (context.length ? `<div class="nav-group"><div class="nav-label">This page</div>${context.map(link).join('')}</div>` : '')
            + `<div class="nav-group"><div class="nav-label">Admin</div>${NAV_ITEMS.slice(2).map(link).join('')}</div>`;
    }

    /** The left rail and the top bar; the page body is unchanged below them. */
    function renderShell() {
        const title = (NAV_ITEMS.concat(contextNavItems()).find(item => isActive(item.href)) || {}).label || 'Dashboard';
        return {
            sidebar: `<aside class="sidebar">
                <div class="brand">PlexSpaces<small>Dashboard</small></div>
                ${renderNav()}
                <div class="nav-foot" id="header-user"></div>
            </aside>`,
            topbar: `<div class="topbar">
                <div class="crumbs"><span>Dashboard / </span>${escapeHtml(title)}</div>
                <div class="spacer"></div>
                <div class="refresh" id="refresh-state"><i></i><span id="refresh-label">live</span></div>
            </div>`,
        };
    }

    function renderFooter(systemInfo) {
        if (!systemInfo) return '';
        const version = systemInfo.version || '-';
        const uptime = systemInfo.uptime_seconds ? formatUptime(systemInfo.uptime_seconds) : '-';
        return `<footer class="dashboard-footer">
            <span>PlexSpaces ${escapeHtml(version)}</span>
            <span>Uptime: ${escapeHtml(uptime)}</span>
        </footer>`;
    }

    function formatUptime(seconds) {
        const d = Math.floor(seconds / 86400);
        const h = Math.floor((seconds % 86400) / 3600);
        const m = Math.floor((seconds % 3600) / 60);
        if (d > 0) return `${d}d ${h}h ${m}m`;
        if (h > 0) return `${h}h ${m}m`;
        return `${m}m`;
    }

    function injectLayout() {
        const container = document.querySelector('.dashboard-container');
        if (!container) return;

        const shell = renderShell();
        document.body.insertAdjacentHTML('afterbegin', shell.sidebar);
        container.insertAdjacentHTML('beforebegin', shell.topbar);

        // Load current user
        loadCurrentUser();
    }

    async function loadCurrentUser() {
        try {
            const response = await fetch('/api/v1/auth/me', { credentials: 'include' });
            if (response.status === 401) return;
            if (!response.ok) return;
            const user = await response.json();
            const el = document.getElementById('header-user');
            if (!el) return;
            const name = user.display_name || user.email || user.user_id || '';
            const label = user.is_admin ? name + ' (Admin)' : name;
            el.innerHTML = `<span title="${escapeHtml(user.email || '')}">${escapeHtml(label)}</span><a href="/dashboard" class="logout-link">Logout</a>`;
            // Logout changes state, so it is a POST (a link or image cannot trigger it).
            el.querySelector('.logout-link').addEventListener('click', async (event) => {
                event.preventDefault();
                try {
                    const result = await fetch('/api/v1/auth/logout', { method: 'POST', credentials: 'include' });
                    if (!result.ok) throw new Error('logout answered ' + result.status);
                    window.location.assign('/dashboard');
                } catch (error) {
                    // The session is still open: say so instead of showing the login page.
                    event.target.textContent = 'Logout failed, try again';
                }
            });
        } catch (e) { /* ignore */ }
    }

    // Shared fetchJson with auth redirect (single redirect guard)
    let _redirecting = false;
    window.dashboardFetchJson = async function(url, options) {
        if (_redirecting) throw new Error('Redirecting to login...');
        const response = await fetch(url, {
            headers: { 'Accept': 'application/json' },
            credentials: 'include',
            ...options,
        });
        if (response.status === 401) {
            if (!_redirecting) {
                _redirecting = true;
                window.location.href = '/api/v1/auth/oidc/login';
            }
            throw new Error('Redirecting to login...');
        }
        if (!response.ok) {
            throw new Error(`Request failed: ${response.status}`);
        }
        return response.json();
    };


    // ── Polling: one timer per page that stops while the tab is hidden ──────────────────────
    let pollTimer = null;
    let lastRun = null;
    function setRefreshState(paused) {
        const el = document.getElementById('refresh-state');
        if (!el) return;
        el.classList.toggle('paused', paused);
        const label = document.getElementById('refresh-label');
        if (label) label.textContent = paused ? 'paused (tab hidden)' : 'live · updated ' + (lastRun ? lastRun.toLocaleTimeString() : '');
    }
    /** Runs `load` now and every `ms`; nothing runs while the tab is hidden, and one run
     * happens as soon as it is visible again. A run still in flight is never overlapped. */
    window.dashboardPoll = function(load, ms) {
        let running = false;
        const tick = async () => {
            if (document.hidden || running) return;
            running = true;
            try { await load(); lastRun = new Date(); } finally { running = false; setRefreshState(false); }
        };
        tick();
        pollTimer = setInterval(tick, ms);
        document.addEventListener('visibilitychange', () => {
            if (document.hidden) setRefreshState(true); else tick();
        });
    };

    // ── Charts: small SVG line chart, no dependency ─────────────────────────────────────────
    const PALETTE = ['#2f6fed', '#e5484d', '#18a572', '#f5a524', '#8e4ec6', '#12a5bd'];
    const FORMATS = {
        bytes: v => v >= 2 ** 30 ? (v / 2 ** 30).toFixed(1) + ' GB' : v >= 2 ** 20 ? (v / 2 ** 20).toFixed(1) + ' MB' : v >= 1024 ? (v / 1024).toFixed(1) + ' KB' : Math.round(v) + ' B',
        percent: v => v.toFixed(1) + '%',
        ms: v => v >= 1000 ? (v / 1000).toFixed(2) + ' s' : v.toFixed(v < 10 ? 2 : 0) + ' ms',
        count: v => Math.abs(v) >= 1e6 ? (v / 1e6).toFixed(1) + 'M' : Math.abs(v) >= 1e3 ? (v / 1e3).toFixed(1) + 'k' : String(Math.round(v * 100) / 100),
    };
    function niceMax(v) {
        if (!(v > 0)) return 1;
        const mag = Math.pow(10, Math.floor(Math.log10(v)));
        for (const step of [1, 1.5, 2, 2.5, 3, 4, 5, 6, 8, 10]) if (step * mag >= v) return step * mag;
        return 10 * mag;
    }
    /** opts: { time: [epoch seconds], series: [{ label, values: [number], color? }], unit, height }
     * Draws into `target` (replacing what was there). Hover shows the values at that time. */
    window.PlexCharts = {
        line(target, opts) {
            if (!target) return;
            const times = opts.time || [];
            const series = opts.series || [];
            if (times.length < 2) {
                target.innerHTML = '<div class="pc-empty">Collecting data…</div>';
                return;
            }
            const fmt = FORMATS[opts.unit] || FORMATS.count;
            const width = 520, height = opts.height || 210;
            const left = 54, right = 10, top = 8, bottom = 24;
            const pw = width - left - right, ph = height - top - bottom;
            const yMax = niceMax(Math.max(...series.flatMap(s => s.values.map(Number).filter(Number.isFinite)), 0));
            const t0 = times[0], t1 = times[times.length - 1];
            const sx = t => left + (t1 === t0 ? 0 : (t - t0) / (t1 - t0) * pw);
            const sy = v => top + ph - (Number(v) || 0) / yMax * ph;
            let svg = `<svg viewBox="0 0 ${width} ${height}" role="img">`;
            for (let i = 0; i <= 4; i++) {
                const v = yMax * i / 4;
                svg += `<line class="pc-grid" x1="${left}" x2="${left + pw}" y1="${sy(v).toFixed(1)}" y2="${sy(v).toFixed(1)}"/>`
                    + `<text class="pc-axis" x="${left - 6}" y="${(sy(v) + 3.5).toFixed(1)}" text-anchor="end">${escapeHtml(fmt(v))}</text>`;
            }
            for (let i = 0; i <= 3; i++) {
                const t = t0 + (t1 - t0) * i / 3;
                svg += `<text class="pc-axis" x="${sx(t).toFixed(1)}" y="${height - 6}" text-anchor="middle">${new Date(t * 1000).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', second: '2-digit' })}</text>`;
            }
            series.forEach((s, k) => {
                const color = s.color || PALETTE[k % PALETTE.length];
                const pts = times.map((t, i) => `${sx(t).toFixed(1)},${sy(s.values[i]).toFixed(1)}`).join(' ');
                svg += `<polyline points="${pts}" fill="none" stroke="${color}" stroke-width="1.8" stroke-linejoin="round"/>`;
            });
            svg += `<line class="pc-cursor" y1="${top}" y2="${top + ph}" stroke="#9ca3af" stroke-dasharray="3 3" style="display:none"/></svg>`;
            const legend = series.length > 1
                ? '<div class="pc-legend">' + series.map((s, k) => `<span><i style="background:${s.color || PALETTE[k % PALETTE.length]}"></i>${escapeHtml(s.label)}</span>`).join('') + '</div>'
                : '';
            target.classList.add('pc-chart');
            target.innerHTML = svg + legend + '<div class="pc-tip" style="display:none"></div>';
            const el = target.querySelector('svg'), cursor = target.querySelector('.pc-cursor'), tip = target.querySelector('.pc-tip');
            el.addEventListener('mousemove', event => {
                const box = el.getBoundingClientRect();
                const x = (event.clientX - box.left) / box.width * width;
                const t = t0 + Math.min(Math.max((x - left) / pw, 0), 1) * (t1 - t0);
                let best = 0;
                times.forEach((v, i) => { if (Math.abs(v - t) < Math.abs(times[best] - t)) best = i; });
                cursor.setAttribute('x1', sx(times[best])); cursor.setAttribute('x2', sx(times[best])); cursor.style.display = '';
                tip.innerHTML = escapeHtml(new Date(times[best] * 1000).toLocaleTimeString()) + '<br>'
                    + series.map(s => `${escapeHtml(s.label)}: ${escapeHtml(fmt(Number(s.values[best]) || 0))}`).join('<br>');
                tip.style.display = '';
                tip.style.left = Math.min(sx(times[best]) / width * box.width + 12, box.width - 140) + 'px';
                tip.style.top = '6px';
            });
            el.addEventListener('mouseleave', () => { cursor.style.display = 'none'; tip.style.display = 'none'; });
        },
    };

    window.dashboardFormat = FORMATS;

    window.dashboardEscapeHtml = escapeHtml;
    window.dashboardRenderFooter = renderFooter;

    // Auto-inject on DOMContentLoaded
    if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', injectLayout);
    } else {
        injectLayout();
    }
})();
