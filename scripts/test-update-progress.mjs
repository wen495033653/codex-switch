import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { createServer } from 'vite';

async function fixture(api = {}) {
  const values = [];
  let cursor = 0;
  const context = vm.createContext({ window: { api }, console });
  const stubs = {
    react: {
      useEffect() {},
      useRef: initial => ({ current: initial }),
      useState(initial) {
        const index = cursor++;
        if (!(index in values)) values[index] = typeof initial === 'function' ? initial() : initial;
        return [values[index], value => { values[index] = typeof value === 'function' ? value(values[index]) : value; }];
      },
    },
    '../utils/errors': { getErrorMessage: (error, fallback) => error?.message || fallback },
  };
  const source = fs.readFileSync(new URL('../renderer/src/hooks/useUpdateFlow.js', import.meta.url), 'utf8');
  const module = new vm.SourceTextModule(source, { context });
  await module.link(async specifier => {
    const exports = stubs[specifier];
    if (!exports) throw Error(`Unexpected import ${specifier}`);
    return new vm.SyntheticModule(Object.keys(exports), function () {
      for (const [name, value] of Object.entries(exports)) this.setExport(name, value);
    }, { context });
  });
  await module.evaluate();
  return {
    render() {
      cursor = 0;
      return module.namespace.useUpdateFlow({ settings: {}, settingsLoaded: false, toast() {}, toastError() {} });
    },
  };
}

const downloading = percent => ({ status: 'downloading', progress: { percent } });

test('download progress replaces the dialog state only when the shown percent changes', async () => {
  const f = await fixture();
  f.render().applyUpdateStatus(downloading(10.2));
  const first = f.render().updateModal;
  assert.equal(first.status, 'downloading');
  assert.equal(first.visible, true);
  assert.equal(first.progress, 10.2);

  f.render().applyUpdateStatus(downloading(10.4));
  assert.equal(f.render().updateModal, first);

  f.render().applyUpdateStatus(downloading(10.6));
  const next = f.render().updateModal;
  assert.notEqual(next, first);
  assert.equal(next.progress, 10.6);

  f.render().applyUpdateStatus({ status: 'downloaded', update: { version: '9.9.9' } });
  assert.equal(f.render().updateModal.status, 'downloaded');
  assert.equal(f.render().updateModal.progress, 100);
});

test('a resolved download enables installation even when the completed event is lost', async () => {
  const download = Promise.withResolvers();
  const f = await fixture({ downloadUpdate: () => download.promise });
  const action = f.render().confirmUpdateAction();
  f.render().applyUpdateStatus(downloading(43));
  assert.equal(f.render().updateModal.loading, true);
  download.resolve({ downloaded: true, update: { version: '9.9.9', release_notes: 'Fix' } });
  await action;
  const completed = f.render().updateModal;
  assert.equal(completed.status, 'downloaded');
  assert.equal(completed.progress, 100);
  assert.equal(completed.loading, false);
  assert.equal(completed.remoteVersion, '9.9.9');
  assert.equal(completed.notes, 'Fix');
  f.render().applyUpdateStatus(downloading(99));
  assert.equal(f.render().updateModal, completed);
});

test('late download results cannot undo installation and restart is shown in both languages', async t => {
  const download = Promise.withResolvers();
  const install = Promise.withResolvers();
  const f = await fixture({ downloadUpdate: () => download.promise, installUpdate: () => install.promise });
  const downloadingAction = f.render().confirmUpdateAction();
  f.render().applyUpdateStatus({ status: 'downloaded', update: { version: '9.9.9' } });
  const installingAction = f.render().confirmUpdateAction();
  download.resolve({ downloaded: true });
  await downloadingAction;
  assert.equal(f.render().updateModal.status, 'installing');
  assert.equal(f.render().updateModal.loading, true);
  install.resolve({ ok: true });
  await installingAction;
  f.render().applyUpdateStatus({ status: 'downloaded' });
  const updateModal = f.render().updateModal;
  assert.equal(updateModal.status, 'restarting');
  assert.equal(updateModal.loading, true);

  const server = await createServer({
    configFile: fileURLToPath(new URL('../vite.config.mjs', import.meta.url)),
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    appType: 'custom',
    logLevel: 'error'
  });
  t.after(() => server.close());
  const { default: UpdateDialog } = await server.ssrLoadModule('/src/components/UpdateDialog.jsx');
  const { I18nProvider } = await server.ssrLoadModule('/src/i18n.jsx');
  for (const [preference, label] of [['zh-CN', '正在重启...'], ['en', 'Restarting...']]) {
    const html = renderToStaticMarkup(createElement(I18nProvider, { preference },
      createElement(UpdateDialog, { updateModal })));
    assert.ok(html.includes(`<span class="update-dialog-value">${label}</span>`));
    assert.ok(html.includes(`>${label}</button>`));
    assert.doesNotMatch(html, /处理中|Processing/);
  }
});

test('an installation failure displays the error and unlocks the dialog', async () => {
  const f = await fixture({ installUpdate: async () => { throw new Error('安装更新失败: access denied'); } });
  f.render().applyUpdateStatus({ status: 'downloaded', update: { version: '9.9.9' } });
  await f.render().confirmUpdateAction();
  const failed = f.render().updateModal;
  assert.equal(failed.status, 'error');
  assert.equal(failed.error, '安装更新失败: access denied');
  assert.equal(failed.visible, true);
  assert.equal(failed.loading, false);
});
