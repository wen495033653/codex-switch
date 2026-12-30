import { useEffect, useState } from 'react';
import { GPT_POOL_URL } from '../utils/appState';
import { resetNoticeExpiry } from '../utils/resetNotice';

export function useResetNotice(toastError) {
  const [plan, setPlan] = useState(null);

  useEffect(() => {
    if (!window.api?.isTauriRuntime) return;
    let timer;
    let active = true;
    let updated = false;
    function apply(snapshot) {
      clearTimeout(timer);
      const remaining = resetNoticeExpiry(snapshot) - Date.now();
      setPlan(remaining > 0 ? snapshot.upcoming : null);
      if (remaining > 0) timer = setTimeout(() => setPlan(null), remaining);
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

  async function openResetDetails() {
    try {
      await window.api.openExternalUrl(`${GPT_POOL_URL}/resets/`);
    } catch (error) {
      toastError(error, '打开重置公告失败');
    }
  }

  return { plan, openResetDetails };
}
