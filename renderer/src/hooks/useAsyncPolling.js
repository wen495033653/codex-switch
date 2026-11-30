import { useEffect, useRef } from 'react';
import { getWindowActivity, subscribeWindowActivity } from './windowActivity';

export function useAsyncPolling(callback, {
  enabled = true,
  intervalMs,
  pauseWhenHidden = true,
  refreshOnFocus = false,
  refreshKey = null,
  refreshOnVisible = true,
  runImmediately = true
} = {}) {
  const callbackRef = useRef(callback);
  const generationRef = useRef(0);
  const inFlightRef = useRef(false);

  useEffect(() => {
    callbackRef.current = callback;
  }, [callback]);

  useEffect(() => {
    const generation = generationRef.current + 1;
    generationRef.current = generation;
    let disposed = false;

    const isCurrent = () => !disposed && generationRef.current === generation;
    const run = async () => {
      if (!enabled || inFlightRef.current) return;
      if (pauseWhenHidden && !getWindowActivity().visible) return;

      inFlightRef.current = true;
      try {
        await callbackRef.current({ isCurrent });
      } finally {
        inFlightRef.current = false;
      }
    };

    if (runImmediately) void run();

    const timer = enabled && Number(intervalMs) > 0
      ? window.setInterval(() => void run(), Number(intervalMs))
      : null;
    const unsubscribeActivity = enabled && (refreshOnFocus || refreshOnVisible || pauseWhenHidden)
      ? subscribeWindowActivity((next, prev) => {
        if (refreshOnVisible && next.visible && !prev.visible) {
          void run();
          return;
        }
        if (refreshOnFocus && next.focused && !prev.focused) {
          void run();
        }
      })
      : (() => {});

    return () => {
      disposed = true;
      generationRef.current += 1;
      if (timer !== null) window.clearInterval(timer);
      unsubscribeActivity();
    };
  }, [enabled, intervalMs, pauseWhenHidden, refreshKey, refreshOnFocus, refreshOnVisible, runImmediately]);
}
