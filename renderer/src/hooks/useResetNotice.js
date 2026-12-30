import { useEffect, useState } from 'react';
import { GPT_POOL_URL } from '../utils/appState';
import { resetNoticeExpiry } from '../utils/resetNotice';

export function useResetNotice(toastError) {
  const [notice, setNotice] = useState(null);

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

  async function openResetSite(fromBackup) {
    try {
      const origin = fromBackup ? GPT_POOL_URL : 'https://www.gpt-pool.com';
      await window.api.openExternalUrl(`${origin}/resets/`);
    } catch (error) {
      toastError(error, '打开重置公告失败');
    }
  }

  return {
    plan: notice?.upcoming,
    openResetDetails: () => openResetSite(notice?.fromBackup),
    openResetWebsite: () => openResetSite(false)
  };
}
