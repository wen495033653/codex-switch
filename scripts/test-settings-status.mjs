import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { createServer } from 'vite';

let server;
let proxySaveFeedback;
let ProxySettingsTab;
let I18nProvider;
let EMPTY_REMOTE_CONTROL_STATUS;

before(async () => {
  server = await createServer({
    configFile: fileURLToPath(new URL('../vite.config.mjs', import.meta.url)),
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    appType: 'custom',
    logLevel: 'error'
  });
  ({ proxySaveFeedback } = await server.ssrLoadModule('/src/utils/codexSettingsStatus.js'));
  ({ default: ProxySettingsTab } = await server.ssrLoadModule('/src/components/settings/ProxySettingsTab.jsx'));
  ({ I18nProvider } = await server.ssrLoadModule('/src/i18n.jsx'));
  ({ EMPTY_REMOTE_CONTROL_STATUS } = await server.ssrLoadModule('/src/hooks/useRemoteControlStatus.js'));
});

after(async () => { await server?.close(); });

function renderProxy(proxyStatus, { enabled = true, preference = 'zh-CN' } = {}) {
  const html = renderToStaticMarkup(createElement(I18nProvider, { preference },
    createElement(ProxySettingsTab, {
      remoteControlStatus: EMPTY_REMOTE_CONTROL_STATUS,
      settingsDraft: { codex_proxy_env_enabled: enabled },
      proxyStatus
    })));
  const section = html.match(/<section class="[^"]*settings-proxy-section[^"]*">([\s\S]*?)<\/section>/)?.[1];
  assert.ok(section);
  return section.replace(/<[^>]+>/g, '');
}

test('proxy status distinguishes pending plugin updates from applied file settings and a restart', () => {
  const status = { codex: 'configured', nodeRepl: 'pending', cuaRepl: 'missing' };
  assert.match(renderProxy(status), /Codex·已配置Chrome 插件·待同步Computer Use·未检测到$/);
  const repaired = renderProxy({ ...status, nodeRepl: 'configured', cuaRepl: 'configured', restartRequired: true });
  assert.match(repaired, /Codex·已配置Chrome 插件·已配置Computer Use·已配置/);
  assert.match(repaired, /建议重启 Codex/);
  assert.doesNotMatch(repaired, /已生效/);
});

test('proxy status preserves custom settings, reports errors and hides inactive targets', () => {
  const custom = renderProxy({ codex: 'error', nodeRepl: 'custom', cuaRepl: 'error' }, { preference: 'en' });
  assert.match(custom, /Codex·Failed to readChrome extension·Custom \(preserved\)Computer Use·Sync failed/);
  assert.match(renderProxy(undefined), /Chrome 插件·检测中/);
  const disabled = { codex: 'disabled', nodeRepl: 'disabled', cuaRepl: 'disabled' };
  assert.doesNotMatch(renderProxy(disabled, { enabled: false }), /Chrome 插件|Computer Use/);
  assert.match(renderProxy({ ...disabled, restartRequired: true }, { enabled: false }), /建议重启 Codex/);
});

test('proxy save preserves restart requirement and surfaces runtime failure', () => {
  const result = proxySaveFeedback({ message: '配置已保存', restartRequired: true, remoteControl: { error: 'fixture connection error' } });
  assert.equal(result.restartRequired, true);
  assert.equal(result.warning, true);
  assert.equal(result.message, '配置已保存 远程控制代理更新失败：fixture connection error');
  assert.equal(proxySaveFeedback({ message: '配置已保存' }).warning, false);
});
