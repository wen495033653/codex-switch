import { useEffect, useState } from 'react';
import { GPT_POOL_URL } from '../utils/appState';
import { isResetDismissed, resetNoticeExpiry } from '../utils/resetNotice';

const DISMISSED_KEY = 'codex-switch.dismissed-reset-notice';

function readDismissedReset() {
  try {
    return JSON.parse(window.localStorage.getItem(DISMISSED_KEY));
  } catch (error) {
    console.error('[readDismissedReset]', error);
    return null;
  }
}

export function useResetNotice(toastError) {
  const [notice, setNotice] = useState(null);
  const [dismissed, setDismissed] = useState(readDismissedReset);
  const plan = notice?.upcoming;

  useEffect(() => {
    if (!window.api?.isTauriRuntime) return;
    let timer;
    let active = true;
    let updated = false;
    function apply(snapshot) {
      clearTimeout(timer);
      const remaining = resetNoticeExpiry(snapshot) - Date.now();
      setNotice(remaining > 0 ? snapshot : null);
      if (remaining > 0) timer = setTimeout(() => setNotice(null), remaining);
    }
    const unsubscribe = window.api.onResetNotice(snapshot => {
      updated = true;
      apply(snapshot);
    });
    window.api.getResetNotice().then(snapshot => {
      if (active && !updated) apply(snapshot);
    }).catch(error => console.error('[get_reset_notice]', error));
    return () => {
      active = false;
      unsubscribe();
      clearTimeout(timer);
    };
  }, []);

  function dismiss() {
    const receipt = { time: plan.time, url: plan.url };
    setDismissed(receipt);
    try {
      window.localStorage.setItem(DISMISSED_KEY, JSON.stringify(receipt));
    } catch (error) {
      toastError(error, '保存预告关闭状态失败');
    }
  }

  async function openResetSite(fromBackup) {
    try {
      const origin = fromBackup ? GPT_POOL_URL : 'https://www.gpt-pool.com';
      await window.api.openExternalUrl(`${origin}/resets/`);
    } catch (error) {
      toastError(error, '打开重置公告失败');
    }
  }

  return {
    plan: isResetDismissed(plan, dismissed) ? null : plan,
    dismiss,
    openResetDetails: () => openResetSite(notice?.fromBackup),
    openResetWebsite: () => openResetSite(false)
  };
}
