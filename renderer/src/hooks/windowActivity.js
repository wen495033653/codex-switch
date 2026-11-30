import { computeWindowActivity, normalizeNativeWindowActivity } from '../utils/windowActivity';

const listeners = new Set();

let nativeActivity = null;
let nativeRevision = 0;
let lastNotified = null;
let syncPromise = null;
let teardownBridge = null;

function readDocumentActivity() {
  if (typeof document === 'undefined') {
    return { documentVisibilityState: 'visible', documentHasFocus: true };
  }
  return {
    documentVisibilityState: document.visibilityState,
    documentHasFocus: typeof document.hasFocus === 'function' ? document.hasFocus() : true
  };
}

export function getWindowActivity() {
  const { documentVisibilityState, documentHasFocus } = readDocumentActivity();
  return computeWindowActivity({
    documentVisibilityState,
    documentHasFocus,
    nativeActivity
  });
}

function notifyListeners() {
  const next = getWindowActivity();
  const prev = lastNotified || next;
  lastNotified = next;
  if (next.visible === prev.visible && next.focused === prev.focused) {
    return;
  }
  listeners.forEach(listener => listener(next, prev));
}

function applyNativeActivity(payload) {
  const normalized = normalizeNativeWindowActivity(payload);
  if (!normalized) return;
  nativeRevision += 1;
  nativeActivity = normalized;
  notifyListeners();
}

export async function syncWindowActivity() {
  if (typeof window === 'undefined' || typeof window.api?.getMainWindowActivity !== 'function') {
    return getWindowActivity();
  }
  if (!syncPromise) {
    const startRevision = nativeRevision;
    syncPromise = Promise.resolve()
      .then(() => window.api.getMainWindowActivity())
      .then(payload => {
        if (nativeRevision !== startRevision) return getWindowActivity();
        const normalized = normalizeNativeWindowActivity(payload);
        if (normalized) {
          nativeActivity = normalized;
          notifyListeners();
        }
        return getWindowActivity();
      })
      .catch(err => {
        console.error('[get_main_window_activity] failed to query window activity', err);
        return getWindowActivity();
      })
      .finally(() => {
        syncPromise = null;
      });
  }
  return syncPromise;
}

function ensureBridgeAttached() {
  if (teardownBridge || typeof window === 'undefined' || typeof document === 'undefined') {
    return;
  }
  lastNotified = getWindowActivity();
  const handleDomActivityChange = () => notifyListeners();
  document.addEventListener('visibilitychange', handleDomActivityChange);
  window.addEventListener('focus', handleDomActivityChange);
  window.addEventListener('blur', handleDomActivityChange);
  const offNative = typeof window.api?.onMainWindowActivity === 'function'
    ? window.api.onMainWindowActivity(applyNativeActivity)
    : (() => {});
  void syncWindowActivity();

  teardownBridge = () => {
    document.removeEventListener('visibilitychange', handleDomActivityChange);
    window.removeEventListener('focus', handleDomActivityChange);
    window.removeEventListener('blur', handleDomActivityChange);
    offNative();
    teardownBridge = null;
  };
}

export function subscribeWindowActivity(listener) {
  listeners.add(listener);
  ensureBridgeAttached();
  return () => {
    listeners.delete(listener);
    if (listeners.size === 0 && teardownBridge) {
      teardownBridge();
    }
  };
}
