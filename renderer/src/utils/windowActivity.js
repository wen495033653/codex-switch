export function normalizeNativeWindowActivity(payload) {
  if (!payload || typeof payload !== 'object' || typeof payload.visible !== 'boolean') {
    return null;
  }
  const visible = payload.visible;
  const focused = typeof payload.focused === 'boolean' ? visible && payload.focused : null;
  return { visible, focused };
}

export function computeWindowActivity({
  documentVisibilityState,
  documentHasFocus,
  nativeActivity = null
}) {
  const domVisible = documentVisibilityState !== 'hidden';
  const domFocused = Boolean(documentHasFocus);
  const normalized = normalizeNativeWindowActivity(nativeActivity);
  if (normalized) {
    const visible = domVisible && normalized.visible;
    const focused = visible && (
      typeof normalized.focused === 'boolean' ? normalized.focused : domFocused
    );
    return { visible, focused };
  }
  return {
    visible: domVisible,
    focused: domVisible && domFocused
  };
}
