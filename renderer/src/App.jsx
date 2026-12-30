import { useEffect, useRef, useState } from 'react';
import { AppDialogs, AppMainView, AppNavbar, DevDiagnosticsPanel, UsageStatsDetailDrawer } from './components';
import { DEFAULT_UI_LANGUAGE, getStoredLanguagePreference, I18nProvider, translate, translateRuntimeText } from './i18n';
import {
  DEFAULT_CODEX_STATE,
  DEFAULT_SETTINGS,
  GPT_POOL_URL,
  getActiveApiProfile,
  normalizeApiProfiles
} from './utils/appState';
import { createPollingErrorLog } from './utils/pollingErrorLog';
import { DEFAULT_BILLS_FILTER, billsFilterForOwner, billsFilterForSession } from './utils/usageBills';
import {
  useAddAccountFlow,
  useAccountOperations,
  useAccountPagination,
  useAppBootstrap,
  useApiModeDraft,
  useAsyncPolling,
  useCodexAppInstances,
  useCodexSessionSync,
  useCurrentModeSummary,
  useDevDiagnostics,
  useIdeReopen,
  useModeSwitching,
  useRefreshAllFlow,
  useRefreshTokenModal,
  useResetNotice,
  useSettingsActions,
  useToast,
  useUpdateFlow
} from './hooks';

const IS_DEV_BUILD = import.meta.env.DEV;
export default function App() {
  if (IS_DEV_BUILD && isDevLogWindow()) {
    return (
      <I18nProvider preference={getStoredLanguagePreference()}>
        <DevLogWindow />
      </I18nProvider>
    );
  }

  return <MainApp />;
}

function isDevLogWindow() {
  if (typeof window === 'undefined') return false;
  if (window.__CODEX_SWITCH_WINDOW_LABEL === 'dev-log') return true;
  const tauriWindowLabel = window.__TAURI_INTERNALS__?.metadata?.currentWindow?.label;
  if (tauriWindowLabel === 'dev-log') return true;
  return new URLSearchParams(window.location.search).get('window') === 'dev-log';
}

function DevLogWindow() {
  const devDiagnostics = useDevDiagnostics({ enabled: IS_DEV_BUILD });
  const hideDevLogWindow = async () => {
    if (window.api && typeof window.api.hideDevLogWindow === 'function') {
      try {
        await window.api.hideDevLogWindow();
        return;
      } catch (err) {
        // Fall through to the browser close path in dev:renderer.
        console.error('[hide_dev_log_window] failed to hide the dev log window', err);
      }
    }
    window.close();
  };

  return (
    <div className="app dev-build dev-log-window">
      <DevDiagnosticsPanel
        entries={devDiagnostics.entries}
        errorCount={devDiagnostics.errorCount}
        onClear={devDiagnostics.clear}
        onToggle={hideDevLogWindow}
        warningCount={devDiagnostics.warningCount}
      />
    </div>
  );
}

function MainApp() {
  const [store, setStore] = useState({ accounts: [], active_id: '' });
  const [codexState, setCodexState] = useState(DEFAULT_CODEX_STATE);
  const [settings, setSettings] = useState(DEFAULT_SETTINGS);
  const [settingsDraft, setSettingsDraft] = useState(DEFAULT_SETTINGS);
  const [search, setSearch] = useState('');
  const [filter, setFilter] = useState('ALL');
  const [viewMode, setViewMode] = useState('accounts');
  const [settingsTab, setSettingsTab] = useState('general');
  const [appVersion, setAppVersion] = useState('');
  const [dataDir, setDataDir] = useState('');
  const [usageStats, setUsageStats] = useState({ subscriptions: {}, api_profiles: {}, warnings: [] });
  const [usageStatsDetail, setUsageStatsDetail] = useState(null);
  const [usageBillsFilter, setUsageBillsFilter] = useState(DEFAULT_BILLS_FILTER);
  const [sessionTarget, setSessionTarget] = useState(null);

  const [settingsLoaded, setSettingsLoaded] = useState(false);
  const [storedLanguagePreference] = useState(getStoredLanguagePreference);
  const devDiagnostics = useDevDiagnostics({ enabled: IS_DEV_BUILD });
  const { message, toast, toastError } = useToast();
  const resetNotice = useResetNotice(toastError);
  const {
    codexAppInstanceStatus,
    openCodexAppInstance,
    openingCodexAppTarget,
    refreshCodexAppInstanceStatus
  } = useCodexAppInstances({ toast, toastError });
  const [remoteControlNotice, setRemoteControlNotice] = useState({
    visible: false,
    message: ''
  });
  const [usageStatsErrorLog] = useState(() => createPollingErrorLog('usage_stats_get'));
  const lastUsageStatsJsonRef = useRef('');
  const refreshUsageStats = async () => {
    if (!window.api || typeof window.api.getUsageStats !== 'function') return null;
    try {
      const res = await window.api.getUsageStats();
      if (res && res.ok === true) {
        usageStatsErrorLog.succeeded();
        const serialized = JSON.stringify(res);
        // New bills for an unattributed thread can leave the aggregate totals unchanged.
        if (viewMode === 'bills' || serialized !== lastUsageStatsJsonRef.current) {
          lastUsageStatsJsonRef.current = serialized;
          setUsageStats(res);
        }
      } else {
        usageStatsErrorLog.failed(res);
      }
      return res;
    } catch (err) {
      usageStatsErrorLog.failed(err);
      return null;
    }
  };
  const openDevLogWindow = async () => {
    if (!window.api || typeof window.api.openDevLogWindow !== 'function') {
      toast('开发日志窗口需要在桌面应用中打开', 5000);
      return;
    }
    try {
      await window.api.openDevLogWindow();
    } catch (err) {
      toastError(err, '打开开发日志失败', 7000);
    }
  };
  const {
    closeRefreshAllModal,
    handleRefreshAll,
    openRefreshAllModal,
    refreshAllStarting,
    refreshAllStatus,
    refreshModal,
    setRefreshAllStatus
  } = useRefreshAllFlow({
    toast,
    toastError
  });

  const requireStore = (res) => {
    if (res && res.ok !== true) {
      throw new Error(res.message || '请求失败');
    }
    if (res && res.codex_state) {
      setCodexState(res.codex_state);
    }
    return res.store;
  };

  const applySettings = (res) => {
    if (!res || res.ok !== true) {
      throw new Error((res && res.message) || '设置加载失败');
    }

    const rawSettings = res.settings && typeof res.settings === 'object'
      ? res.settings
      : {};
    const nextApiProfiles = normalizeApiProfiles(rawSettings.api_profiles, rawSettings.api_mode);
    const nextActiveApiProfile = getActiveApiProfile({
      ...rawSettings,
      api_profiles: nextApiProfiles
    });
    const nextSettings = {
      ...DEFAULT_SETTINGS,
      ...rawSettings,
      active_api_profile_id: nextActiveApiProfile.id,
      api_profiles: nextApiProfiles,
      api_mode: nextActiveApiProfile
    };
    setSettings(nextSettings);
    setSettingsDraft(nextSettings);
    setApiProfiles(nextSettings.api_profiles || DEFAULT_SETTINGS.api_profiles);
    setActiveApiProfileId(nextSettings.active_api_profile_id || DEFAULT_SETTINGS.active_api_profile_id);
    setApiDraft(nextSettings.api_mode || DEFAULT_SETTINGS.api_mode);
    setSettingsLoaded(true);
    return nextSettings;
  };

  // useRemoteControlStatus only calls this with a result that carries settings.
  const handleCodexRemoteControlAutoDisabled = (res) => {
    try {
      applySettings(res);
    } catch (err) {
      toastError(err, '同步远程控制状态失败', 7000);
    }

    if (res && res.codex_state) {
      setCodexState(res.codex_state);
    }
    if (res && res.store) {
      setStore(res.store);
    }

    if (!res || res.autoDisabled !== true) return;

    if (res.runtimeError) {
      toastError(new Error(res.runtimeError), '远程控制运行配置同步失败', 7000);
    }

    const autoDisabledMessage = translateRuntimeText(res.message || '远程控制已关闭并切换到 API 模式');
    const noticeMessage = res.runtimeError
      ? '远程控制已关闭并清空账号；API 运行配置同步失败，请重试'
      : res.restartRequired
        ? translate('{message}；重启 Codex 后生效', { message: autoDisabledMessage })
        : res.processStatusError
          ? translate('{message}；无法确认 Codex 运行状态，建议重启', { message: autoDisabledMessage })
          : (res.message || '当前控制账号过期，远程控制关闭');

    setRemoteControlNotice({
      visible: true,
      message: noticeMessage
    });
  };

  const handleRes = (res) => {
    const nextStore = requireStore(res);
    if (res && res.message) toast(res.message);
    setStore(nextStore);
    return res;
  };

  const saveApiTestResults = async (apiTestResults) => {
    const nextApiTestResults = apiTestResults && typeof apiTestResults === 'object'
      ? apiTestResults
      : {};
    setSettings(prev => ({ ...prev, api_test_results: nextApiTestResults }));
    setSettingsDraft(prev => ({ ...prev, api_test_results: nextApiTestResults }));
    try {
      const res = await window.api.updateSettings({ api_test_results: nextApiTestResults });
      applySettings(res);
    } catch (err) {
      toastError(err, '保存 API 预检结果失败', 7000);
    }
  };

  const {
    apiModeActive,
    currentAccountId,
    currentModeDetail,
    currentModeLabel,
    maskAccountName,
    subscriptionModeActive
  } = useCurrentModeSummary({
    codexState,
    settings,
    store
  });

  const {
    activeApiProfileId,
    addApiProfile,
    apiProfileDeleteModal,
    apiProfileModal,
    apiProfiles,
    closeApiProfileModal,
    closeDeleteApiProfileModal,
    confirmDeleteApiProfile,
    editApiProfile,
    openDeleteApiProfileModal,
    saveApiProfileModal,
    savingApiProfile,
    setActiveApiProfileId,
    setApiDraft,
    setApiProfiles,
    updateApiProfileModalDraft
  } = useApiModeDraft({
    apiModeActive,
    applySettings,
    toastError
  });

  const {
    accountGridRef,
    counts,
    currentItems,
    page,
    pageSize,
    setPage,
    startIdx,
    total,
    totalPages
  } = useAccountPagination({
    accounts: store.accounts,
    activeId: store.active_id,
    filter,
    search
  });

  const {
    applyUpdateStatus,
    cancelUpdateModal,
    checkingUpdate,
    confirmUpdateAction,
    handleCheckUpdate,
    updateModal
  } = useUpdateFlow({
    settings,
    settingsLoaded,
    toast,
    toastError
  });

  const {
    cancelIdeReopen,
    confirmIdeReopen,
    ideReopenModal,
    ideSummaryText,
    showIdeReopen
  } = useIdeReopen({
    handleRes,
    requireStore,
    setStore,
    toast,
    toastError
  });

  const {
    handleSwitchAccount,
    savingApiMode,
    switching,
    switchToApiModeFromPage
  } = useModeSwitching({
    activeApiProfileId,
    applySettings,
    handleRes,
    onUsageStatsRefresh: () => refreshUsageStats(),
    showIdeReopen,
    toastError
  });

  const {
    closeRefreshTokenModal,
    copyRefreshToken,
    handleRefreshAccountToken,
    openRefreshTokenModal,
    refreshTokenAccountName,
    refreshTokenModal
  } = useRefreshTokenModal({
    maskAccountName,
    requireStore,
    setStore,
    toast,
    toastError
  });

  const {
    addModal,
    applyOauthUpdate,
    cancelOauth,
    captureCurrentAccount,
    closeAddModal,
    copyOauthUrl,
    importAccountsFromBackup,
    importByRefreshToken,
    oauth,
    oauthCallbackSubmitting,
    oauthCallbackUrl,
    openAddModal,
    refreshTokenInput,
    refreshTokenLoading,
    setRefreshTokenInput,
    setOauthCallbackUrl,
    setShowRefreshTokenPanel,
    showRefreshTokenPanel,
    startOauth,
    submitOauthCallbackUrl
  } = useAddAccountFlow({
    handleRes,
    toast,
    toastError
  });

  const {
    openCodexConfigToml,
    openCodexDesktopUpdatePage,
    openDataDir,
    openRepository,
    codexRestartNotice,
    openSettingsPage,
    restartingCodexApp,
    restartCurrentCodexAppNormal,
    codexRemoteControlPendingEnabled,
    savingCodexProxyEnv,
    savingCodexModelInstructions,
    modelInstructionsConfirmation,
    savingCodexRemoteControl,
    savingProxySettings,
    setCodexModelInstructionsEnabled,
    setCodexProxyEnvEnabled,
    setCodexRemoteControlAccountId,
    setCodexRemoteControlEnabled,
    setCodexRestartNoticeMessage,
    setCodexRestartNoticeVisible,
    updateCodexProxySettings,
    updateSettingsDraftAndSave
  } = useSettingsActions({
    applySettings,
    settings,
    settingsDraft,
    setSettingsDraft,
    setViewMode,
    subscriptionModeActive,
    toast,
    toastError
  });

  const {
    closeDeleteAccountModal,
    confirmDeleteAccount,
    deleteAccountDisplayName,
    deleteAccountModal,
    exportAccountsToBackup,
    handleRefreshAccount,
    openDeleteAccountModal,
    refreshingAccountIds
  } = useAccountOperations({
    applySettings,
    handleRes,
    maskAccountName,
    setCodexRestartNoticeMessage,
    setCodexRestartNoticeVisible,
    setStore,
    toast,
    toastError
  });



  useAppBootstrap({
    applyOauthUpdate,
    applySettings,
    applyUpdateStatus,
    requireStore,
    setAppVersion,
    setCodexState,
    setDataDir,
    setRefreshAllStatus,
    setStore,
    toastError
  });

  useAsyncPolling(
    () => refreshUsageStats(),
    { intervalMs: 30000, refreshOnFocus: true }
  );
  // Only the account and API cards show whether a standalone Codex is running.
  useAsyncPolling(
    () => refreshCodexAppInstanceStatus(),
    { enabled: viewMode === 'accounts' || viewMode === 'api', intervalMs: 3000, refreshOnFocus: true }
  );

  useEffect(() => {
    const themePreference = (viewMode === 'settings' ? settingsDraft.ui_theme : settings.ui_theme) || DEFAULT_SETTINGS.ui_theme;
    const systemTheme = window.matchMedia('(prefers-color-scheme: dark)');
    const applyTheme = () => {
      const resolvedTheme = themePreference === 'system'
        ? (systemTheme.matches ? 'dark' : 'light')
        : themePreference;
      document.documentElement.dataset.theme = resolvedTheme;
    };

    applyTheme();
    if (themePreference !== 'system') return undefined;

    systemTheme.addEventListener('change', applyTheme);
    return () => systemTheme.removeEventListener('change', applyTheme);
  }, [settings.ui_theme, settingsDraft.ui_theme, viewMode]);

  useEffect(() => {
    if (!IS_DEV_BUILD) return undefined;
    const baseTitle = (document.title || 'Codex Switch').replace(/^\[DEV\]\s*/, '') || 'Codex Switch';
    document.title = `[DEV] ${baseTitle}`;
    return () => {
      document.title = baseTitle;
    };
  }, []);

  const openGptPoolLanding = async () => {
    try {
      await window.api.openExternalUrl(GPT_POOL_URL);
    } catch (err) {
      toastError(err, '打开 gpt-pool.com 失败');
    }
  };

  const {
    codexSessionSyncEnabled,
    savingCodexSessionSync,
    updateCodexSessionSyncEnabled
  } = useCodexSessionSync({
    applySettings,
    settings,
    setSettingsDraft,
    toastError
  });

  const usageStatsDetailStats = usageStatsDetail
    ? (usageStatsDetail.ownerType === 'api_profile' ? usageStats.api_profiles : usageStats.subscriptions)?.[usageStatsDetail.ownerId] || null
    : null;
  const openUsageBillsForDetail = (range, statsModel) => {
    setUsageBillsFilter(billsFilterForOwner(usageStatsDetail.ownerType, usageStatsDetail.ownerId, range, statsModel));
    setUsageStatsDetail(null);
    setViewMode('bills');
  };
  const openSessionForBill = threadId => {
    setSessionTarget({ threadId });
    setViewMode('sessions');
  };
  const openBillsForSession = threadId => {
    setUsageBillsFilter(billsFilterForSession(threadId));
    setViewMode('bills');
  };
  useEffect(() => {
    if (viewMode !== 'sessions') setSessionTarget(null);
  }, [viewMode]);

  const apiProfileBusy = savingApiMode || savingApiProfile;
  // Until settings load, DEFAULT_SETTINGS would show (and store) zh-CN for everyone.
  const languagePreference = settingsLoaded
    ? (settingsDraft.ui_language || settings.ui_language || DEFAULT_UI_LANGUAGE)
    : storedLanguagePreference;

  return (
    <I18nProvider preference={languagePreference} persist={settingsLoaded}>
    <div className={`app${IS_DEV_BUILD ? ' dev-build' : ''}`}>
      <AppNavbar
        apiModeActive={apiModeActive}
        currentModeDetail={currentModeDetail}
        currentModeLabel={currentModeLabel}
        devErrorCount={devDiagnostics.errorCount}
        devLogCount={devDiagnostics.totalCount}
        devWarningCount={devDiagnostics.warningCount}
        isDevBuild={IS_DEV_BUILD}
        onDevDiagnosticsToggle={openDevLogWindow}
        onAccountsClick={() => setViewMode('accounts')}
        onApiClick={() => setViewMode('api')}
        onBillsClick={() => setViewMode('bills')}
        onCodexClick={() => setViewMode('codex')}
        onSessionsClick={() => setViewMode('sessions')}
        onSettingsClick={() => {
          setSettingsTab('general');
          openSettingsPage();
        }}
        subscriptionModeActive={subscriptionModeActive}
        viewMode={viewMode}
      />

      <div className="main-content" data-view={viewMode}>
        <AppMainView
          viewMode={viewMode}
          settingsPageProps={{
            settingsTab,
            setSettingsTab,
            settingsDraft,
            setSettingsDraft,
            dataDir,
            appVersion,
            checkingUpdate,
            isDevBuild: IS_DEV_BUILD,
            updateSettingsDraftAndSave,
            openDataDir,
            openRepository,
            handleCheckUpdate,
            onOpenGptPool: openGptPoolLanding,
            onOpenResetWebsite: resetNotice.openResetWebsite
          }}
          codexPageProps={{
            accounts: store.accounts,
            codexSessionSyncEnabled,
            settingsDraft,
            setSettingsDraft,
            maskAccountName,
            subscriptionModeActive,
            savingCodexProxyEnv,
            savingCodexModelInstructions,
            modelInstructionsConfirmation,
            savingCodexRemoteControl,
            savingCodexSessionSync,
            savingProxySettings,
            restartingCodexApp,
            restartCurrentCodexAppNormal,
            codexRemoteControlPendingEnabled,
            setCodexModelInstructionsEnabled,
            setCodexProxyEnvEnabled,
            setCodexRemoteControlAccountId,
            setCodexRemoteControlEnabled,
            setCodexSessionSyncEnabled: updateCodexSessionSyncEnabled,
            switching,
            toast,
            toastError,
            updateCodexProxySettings,
            onCodexRemoteControlAutoDisabled: handleCodexRemoteControlAutoDisabled,
            onOpenCodexConfigToml: openCodexConfigToml,
            onOpenCodexDesktopUpdate: openCodexDesktopUpdatePage
          }}
          apiModePageProps={{
            activeApiProfileId,
            apiModeActive,
            apiProfiles,
            apiTestResults: settings.api_test_results,
            onAddApiProfile: addApiProfile,
            onDeleteApiProfile: openDeleteApiProfileModal,
            onEditApiProfile: editApiProfile,
            onOpenUsageStatsDetail: setUsageStatsDetail,
            onOpenCodexAppInstance: profileId => openCodexAppInstance('api', profileId),
            openingCodexAppTarget,
            runningCodexAppInstances: codexAppInstanceStatus.runningByKey,
            onSaveApiTestResults: saveApiTestResults,
            onSwitchToApiMode: switchToApiModeFromPage,
            savingApiMode: apiProfileBusy,
            switching,
            usageStatsByApiProfile: usageStats.api_profiles || {}
          }}
          sessionManagerPageProps={{
            sessionTarget,
            toast,
            toastError,
            onOpenSessionBills: openBillsForSession,
            onSessionTargetHandled: target => setSessionTarget(current => current === target ? null : current)
          }}
          usageBillsPageProps={{
            accounts: store.accounts,
            apiProfiles,
            filter: usageBillsFilter,
            maskAccountName,
            onFilterChange: setUsageBillsFilter,
            onOpenSession: openSessionForBill,
            refreshKey: usageStats
          }}
          accountsPageProps={{
            accountGridRef,
            resetNotice,
            counts,
            currentAccountId,
            currentItems,
            filter,
            maskAccountName,
            onAddAccount: openAddModal,
            onDeleteAccount: openDeleteAccountModal,
            onExportAccounts: exportAccountsToBackup,
            onFilterChange: setFilter,
            onPageChange: setPage,
            onRefreshAccount: handleRefreshAccount,
            onRefreshAllClick: openRefreshAllModal,
            onSearchChange: setSearch,
            onSwitchAccount: handleSwitchAccount,
            onOpenCodexAppInstance: accountId => openCodexAppInstance('account', accountId),
            openingCodexAppTarget,
            runningCodexAppInstances: codexAppInstanceStatus.runningByKey,
            onOpenUsageStatsDetail: setUsageStatsDetail,
            onViewRefreshToken: openRefreshTokenModal,
            page,
            pageSize,
            refreshAllStatus,
            refreshingAccountIds,
            search,
            startIdx,
            switching,
            total,
            totalPages,
            usageStatsBySubscription: usageStats.subscriptions || {}
          }}
        />

        <AppDialogs
          message={message}
          apiProfile={{
            modal: apiProfileModal,
            deleteModal: apiProfileDeleteModal,
            saving: apiProfileBusy || switching,
            onClose: closeApiProfileModal,
            onCancelDelete: closeDeleteApiProfileModal,
            onConfirmDelete: confirmDeleteApiProfile,
            onSave: saveApiProfileModal,
            onUpdate: updateApiProfileModalDraft
          }}
          addAccount={{
            visible: addModal,
            oauth,
            oauthCallbackSubmitting,
            oauthCallbackUrl,
            refreshTokenInput,
            refreshTokenLoading,
            showRefreshTokenPanel,
            onCancelOauth: () => cancelOauth(),
            onCaptureCurrent: captureCurrentAccount,
            onClose: closeAddModal,
            onCopyOauthUrl: copyOauthUrl,
            onImportAccountsFromBackup: importAccountsFromBackup,
            onImportByRefreshToken: importByRefreshToken,
            onRefreshTokenInputChange: setRefreshTokenInput,
            onOauthCallbackUrlChange: setOauthCallbackUrl,
            onStartOauth: startOauth,
            onSubmitOauthCallbackUrl: submitOauthCallbackUrl,
            onToggleRefreshTokenPanel: () => setShowRefreshTokenPanel(v => !v)
          }}
          refreshToken={{
            accountName: refreshTokenAccountName,
            modal: refreshTokenModal,
            onClose: closeRefreshTokenModal,
            onCopy: copyRefreshToken,
            onRefresh: handleRefreshAccountToken
          }}
          remoteControlNotice={{
            visible: remoteControlNotice.visible,
            message: remoteControlNotice.message,
            onClose: () => setRemoteControlNotice({ visible: false, message: '' })
          }}
          deleteAccount={{
            displayName: deleteAccountDisplayName,
            modal: deleteAccountModal,
            onCancel: closeDeleteAccountModal,
            onConfirm: confirmDeleteAccount
          }}
          codexRestartNotice={codexRestartNotice}
          refreshAll={{
            visible: refreshModal,
            isLoading: refreshAllStarting,
            onCancel: closeRefreshAllModal,
            onConfirm: handleRefreshAll
          }}
          ideReopen={{
            modal: ideReopenModal,
            summaryText: ideSummaryText,
            onCancel: cancelIdeReopen,
            onConfirm: confirmIdeReopen
          }}
          update={{
            modal: updateModal,
            onCancel: cancelUpdateModal,
            onConfirm: confirmUpdateAction
          }}
        />
        <UsageStatsDetailDrawer
          detail={usageStatsDetail}
          stats={usageStatsDetailStats}
          onClose={() => setUsageStatsDetail(null)}
          onOpenBills={openUsageBillsForDetail}
        />
      </div>
    </div>
    </I18nProvider>
  );
}
