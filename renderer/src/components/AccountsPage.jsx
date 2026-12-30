import { useState } from 'react';
import AccountCard from './AccountCard';
import Pagination from './Pagination';
import SubscriptionIntelligenceModal from './SubscriptionIntelligenceModal';
import { useSubscriptionModels } from '../hooks';
import { DEFAULT_API_TEST_MODEL } from '../utils/apiPrecheck';
import { getAccountId } from '../utils/auth';
import { runningIntelligenceProgress } from '../utils/intelligenceTests';
import { resetSchedule } from '../utils/resetNotice';
import { useI18n } from '../i18n';

export default function AccountsPage({
    accountGridRef,
    counts,
    currentAccountId,
    currentItems,
    filter,
    intelligence,
    maskAccountName,
    onAddAccount,
    onDeleteAccount,
    onExportAccounts,
    onFilterChange,
    onPageChange,
    onRefreshAccount,
    onRefreshAllClick,
    onSearchChange,
    onSwitchAccount,
    onOpenCodexAppInstance,
    openingCodexAppTarget,
    runningCodexAppInstances,
    onOpenUsageStatsDetail,
    onViewRefreshToken,
    page,
    pageSize,
    refreshAllStatus,
    resetNotice,
    refreshingAccountIds,
    search,
    startIdx,
    switching,
    total,
    totalPages,
    usageStatsBySubscription
}) {
    const { t } = useI18n();
    const [intelligenceTarget, setIntelligenceTarget] = useState(null);
    const [intelligenceModel, setIntelligenceModel] = useState(DEFAULT_API_TEST_MODEL);
    const [modelMenuOpen, setModelMenuOpen] = useState(false);
    const modelList = useSubscriptionModels(intelligenceTarget ? intelligenceTarget.accountId : '');
    const {
        intelligenceRuns,
        runSubscriptionIntelligenceTests,
        selectedTestIds,
        toggleTestSelected
    } = intelligence;
    const intelligenceRun = intelligenceTarget ? intelligenceRuns[intelligenceTarget.accountId] || null : null;
    const intelligenceRunning = Boolean(runningIntelligenceProgress(intelligenceRun));

    return (
        <>
            {resetNotice.plan && (
                <div className="account-reset-notice">
                    <button className="account-reset-link" type="button" onClick={resetNotice.openResetDetails}>
                        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                            <path d="M18 9a6 6 0 0 0-12 0c0 6-2.5 6-2.5 8h17C20.5 15 18 15 18 9ZM10 20a2.5 2.5 0 0 0 4 0" />
                        </svg>
                        <strong>{t('Codex 额度重置')}</strong>
                        <span>{resetSchedule(resetNotice.plan, t)}</span>
                        {(resetNotice.plan.deadline || resetNotice.plan.windowEnd) && <small>{t('北京时间')}</small>}
                        <span className="account-reset-details">{t('查看详情')} <span aria-hidden="true">↗</span></span>
                    </button>
                    <button className="account-reset-close" type="button" onClick={resetNotice.dismiss}
                        aria-label={t('关闭本次预告')} title={t('关闭本次预告')}>
                        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" aria-hidden="true">
                            <path d="M6 6l12 12M18 6L6 18" />
                        </svg>
                    </button>
                </div>
            )}
            <div className="toolbar account-toolbar">
                <div className="account-toolbar-row">
                    <div className="search-wrapper">
                        <svg className="search-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" aria-hidden="true">
                            <circle cx="11" cy="11" r="7" />
                            <path d="m20 20-3.5-3.5" />
                        </svg>
                        <input
                            className="search-input"
                            placeholder={t('搜索账号...')}
                            aria-label={t('搜索账号...')}
                            value={search}
                            onChange={e => onSearchChange(e.target.value)}
                        />
                    </div>
                    <div className="nav-tabs account-filter-tabs">
                        {Object.entries(counts).map(([item, count]) => (
                            <button
                                key={item}
                                type="button"
                                className={`nav-item ${filter === item ? 'active' : ''}`}
                                onClick={() => onFilterChange(item)}
                                aria-pressed={filter === item}
                            >
                                {item === 'ALL' ? t('全部') : item} <span className="account-filter-count">{count}</span>
                            </button>
                        ))}
                    </div>
                    <div className="account-toolbar-actions">
                        <button
                            className={`btn btn-secondary account-refresh-all-button ${refreshAllStatus.running ? 'is-running' : ''}`}
                            title={refreshAllStatus.running
                                ? t('后台刷新中（{completed}/{total}）', {
                                    completed: refreshAllStatus.completed,
                                    total: refreshAllStatus.total
                                })
                                : t('刷新所有配额')}
                            aria-label={refreshAllStatus.running ? t('查看配额刷新进度') : t('刷新所有配额')}
                            aria-busy={refreshAllStatus.running}
                            onClick={onRefreshAllClick}
                        >
                            <svg className={`toolbar-refresh-icon ${refreshAllStatus.running ? 'icon-spin' : ''}`} fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={2} d="M4 4v5h.582m15.356 2A8.001 8.001 0 004.582 9m0 0H9m11 11v-5h-.581m0 0a8.003 8.003 0 01-15.357-2m15.357 2H15" />
                            </svg>
                            <span className="account-refresh-all-label">
                                {refreshAllStatus.running ? t('刷新中') : t('刷新配额')}
                            </span>
                        </button>
                        <button type="button" className="btn btn-secondary account-export-button" onClick={onExportAccounts}>
                            <svg className="toolbar-action-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" aria-hidden="true">
                                <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={2} d="M12 3v12m0 0 4-4m-4 4-4-4M5 18v2h14v-2" />
                            </svg>
                            <span>{t('导出账号')}</span>
                        </button>
                        <button type="button" className="btn btn-primary" onClick={onAddAccount}>
                            <span className="btn-leading-icon" aria-hidden="true">+</span>
                            <span>{t('添加账号')}</span>
                        </button>
                    </div>
                </div>
            </div>

            <div className="list-panel">
                <div className="account-grid" ref={accountGridRef}>
                    {currentItems.map(acc => {
                        const accountId = getAccountId(acc);
                        const usageStats = usageStatsBySubscription && accountId
                            ? usageStatsBySubscription[accountId]
                            : null;
                        return (
                            <AccountCard
                                key={accountId}
                                acc={acc}
                                isCurrent={accountId === currentAccountId}
                                refreshing={refreshAllStatus.running || refreshingAccountIds.has(accountId)}
                                switching={switching}
                                usageStats={usageStats}
                                maskAccountName={maskAccountName}
                                onSwitch={onSwitchAccount}
                                onOpenCodexAppInstance={onOpenCodexAppInstance}
                                openingCodexAppTarget={openingCodexAppTarget}
                                runningCodexAppInstances={runningCodexAppInstances}
                                onRefresh={onRefreshAccount}
                                onDelete={onDeleteAccount}
                                onViewRefreshToken={onViewRefreshToken}
                                onOpenUsageStatsDetail={onOpenUsageStatsDetail}
                                onTestIntelligence={setIntelligenceTarget}
                                intelligenceProgress={runningIntelligenceProgress(intelligenceRuns[accountId])}
                            />
                        );
                    })}

                    {currentItems.length === 0 && (
                        <div className="empty-state empty-state-card">{t('暂无账号数据')}</div>
                    )}
                </div>

                <Pagination
                    onPageChange={onPageChange}
                    page={page}
                    pageSize={pageSize}
                    startIdx={startIdx}
                    total={total}
                    totalPages={totalPages}
                />
            </div>

            {intelligenceTarget && (
                <SubscriptionIntelligenceModal
                    accountName={intelligenceTarget.name}
                    model={intelligenceModel}
                    modelList={modelList}
                    modelMenuOpen={modelMenuOpen}
                    onClose={() => {
                        setIntelligenceTarget(null);
                        setModelMenuOpen(false);
                    }}
                    onModelSelect={setIntelligenceModel}
                    onStart={() => runSubscriptionIntelligenceTests(intelligenceTarget.accountId, intelligenceModel)}
                    onToggleTest={toggleTestSelected}
                    run={intelligenceRun}
                    running={intelligenceRunning}
                    selectedTestIds={selectedTestIds}
                    setModelMenuOpen={setModelMenuOpen}
                />
            )}
        </>
    );
}
