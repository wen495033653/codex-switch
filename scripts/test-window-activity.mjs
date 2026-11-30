import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';
import {
  computeWindowActivity,
  normalizeNativeWindowActivity
} from '../renderer/src/utils/windowActivity.js';

test('normalizeNativeWindowActivity validates payload and clears focus when hidden', () => {
  assert.equal(normalizeNativeWindowActivity(null), null);
  assert.equal(normalizeNativeWindowActivity({}), null);
  assert.deepEqual(normalizeNativeWindowActivity({ visible: false, focused: true }), {
    visible: false,
    focused: false
  });
  assert.deepEqual(normalizeNativeWindowActivity({ visible: true, focused: false }), {
    visible: true,
    focused: false
  });
  assert.deepEqual(normalizeNativeWindowActivity({ visible: true }), {
    visible: true,
    focused: null
  });
});

test('computeWindowActivity pauses when native window is hidden or unfocused even if DOM reports visible/focused', () => {
  // Simulates WebView2 staying visible/focused when the host window is hidden to tray.
  assert.deepEqual(computeWindowActivity({
    documentVisibilityState: 'visible',
    documentHasFocus: true,
    nativeActivity: { visible: false, focused: false }
  }), { visible: false, focused: false });

  assert.deepEqual(computeWindowActivity({
    documentVisibilityState: 'visible',
    documentHasFocus: true,
    nativeActivity: { visible: true, focused: false }
  }), { visible: true, focused: false });

  assert.deepEqual(computeWindowActivity({
    documentVisibilityState: 'hidden',
    documentHasFocus: true,
    nativeActivity: { visible: true, focused: true }
  }), { visible: false, focused: false });

  assert.deepEqual(computeWindowActivity({
    documentVisibilityState: 'visible',
    documentHasFocus: false,
    nativeActivity: { visible: true, focused: true }
  }), { visible: true, focused: true });

  // Browser / mock fallback without native desktop state.
  assert.deepEqual(computeWindowActivity({
    documentVisibilityState: 'visible',
    documentHasFocus: true,
    nativeActivity: null
  }), { visible: true, focused: true });
  assert.deepEqual(computeWindowActivity({
    documentVisibilityState: 'visible',
    documentHasFocus: false,
    nativeActivity: null
  }), { visible: true, focused: false });
});

async function loadWindowActivityBridge({ getMainWindowActivity, onMainWindowActivity }) {
  const docListeners = new Map();
  const winListeners = new Map();
  const doc = {
    visibilityState: 'visible',
    focused: true,
    hasFocus() { return this.focused; },
    addEventListener(type, fn) { docListeners.set(type, fn); },
    removeEventListener(type, fn) { if (docListeners.get(type) === fn) docListeners.delete(type); }
  };
  const win = {
    api: { getMainWindowActivity, onMainWindowActivity },
    addEventListener(type, fn) { winListeners.set(type, fn); },
    removeEventListener(type, fn) { if (winListeners.get(type) === fn) winListeners.delete(type); }
  };
  const context = vm.createContext({ window: win, document: doc, console });
  const utilMod = new vm.SourceTextModule(
    fs.readFileSync(new URL('../renderer/src/utils/windowActivity.js', import.meta.url), 'utf8'),
    { context }
  );
  const hookMod = new vm.SourceTextModule(
    fs.readFileSync(new URL('../renderer/src/hooks/windowActivity.js', import.meta.url), 'utf8'),
    { context }
  );
  await hookMod.link(async specifier => {
    if (specifier === '../utils/windowActivity') return utilMod;
    throw new Error(`Unexpected import: ${specifier}`);
  });
  await hookMod.evaluate();
  return { mod: hookMod.namespace, docListeners, winListeners };
}

test('windowActivity bridge ignores stale initial query after a newer native event and cleans up on unsubscribe', async () => {
  let resolveInitial;
  let nativeHandler = null;
  let unlistened = false;
  const { mod, docListeners, winListeners } = await loadWindowActivityBridge({
    getMainWindowActivity: () => new Promise(resolve => { resolveInitial = resolve; }),
    onMainWindowActivity: handler => {
      nativeHandler = handler;
      return () => { unlistened = true; };
    }
  });

  const changes = [];
  const off = mod.subscribeWindowActivity((next, prev) => changes.push({ next, prev }));
  assert.equal(typeof nativeHandler, 'function');
  await Promise.resolve();
  assert.equal(typeof resolveInitial, 'function');

  // Native event arrives while initial query is still in flight: window hides to tray.
  nativeHandler({ visible: false, focused: false });
  assert.deepEqual({ ...mod.getWindowActivity() }, { visible: false, focused: false });
  assert.equal(changes.length, 1);

  // Stale initial query resolves later with visible=true; must NOT clobber newer event.
  resolveInitial({ visible: true, focused: true });
  await Promise.resolve();
  await Promise.resolve();
  assert.deepEqual({ ...mod.getWindowActivity() }, { visible: false, focused: false });

  off();
  assert.equal(unlistened, true);
  assert.equal(docListeners.size, 0);
  assert.equal(winListeners.size, 0);
});

test('desktopApi, BrandMark, and tauri.conf wire up window activity and 30fps subframe cap', () => {
  const apiSource = fs.readFileSync(new URL('../renderer/src/desktopApi.js', import.meta.url), 'utf8');
  assert.ok(apiSource.includes("getMainWindowActivity: ['get_main_window_activity']"));
  assert.ok(apiSource.includes("onMainWindowActivity: 'main-window-activity'"));

  const brandSource = fs.readFileSync(new URL('../renderer/src/components/BrandMark.jsx', import.meta.url), 'utf8');
  assert.ok(brandSource.includes('animation.setSubframe(false)'));
  assert.ok(brandSource.includes('subscribeWindowActivity'));

  const tauriConf = JSON.parse(fs.readFileSync(new URL('../src-tauri/tauri.conf.json', import.meta.url), 'utf8'));
  const mainWin = tauriConf.app.windows.find(w => w.label === 'main');
  assert.equal(mainWin.visible, false);
  assert.equal(mainWin.focus, false);
});
