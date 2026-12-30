const FRESH_MS = 10 * 60 * 1000;

// Match the desktop notification receipt even when a source returns an older post.
export function isResetDismissed(plan, dismissed) {
  if (!plan || !dismissed) return false;
  return Date.parse(plan.time) <= Date.parse(dismissed.time)
    || Boolean(plan.url && plan.url === dismissed.url);
}

export function resetNoticeExpiry(snapshot) {
  const plan = snapshot?.upcoming;
  if (!plan) return 0;
  const freshUntil = Date.parse(snapshot.checkedAt) + FRESH_MS;
  const end = plan.deadline || plan.windowEnd;
  return end ? Math.min(freshUntil, Date.parse(end)) : freshUntil;
}

function beijingTime(value) {
  return new Date(Date.parse(value) + 8 * 3600000).toISOString().slice(5, 16).replace('T', ' ');
}

export function resetSchedule(plan, t) {
  if (plan.deadline) {
    const time = beijingTime(plan.deadline);
    if (plan.timing === 'by') return t('预计 {time} 前', { time });
    if (plan.timing === 'around') return t('预计 {time} 左右', { time });
    return t('预计 {time}', { time });
  }
  if (plan.windowStart && plan.windowEnd) {
    return t('预计 {start} 至 {end}', {
      start: beijingTime(plan.windowStart), end: beijingTime(plan.windowEnd)
    });
  }
  return t('具体时间待定');
}
