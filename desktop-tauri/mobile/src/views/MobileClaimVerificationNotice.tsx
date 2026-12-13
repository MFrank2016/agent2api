import { useEffect, useSyncExternalStore } from "react";
import {
  cancelClaimVerification,
  configureClaimVerificationHost,
  getClaimVerificationStatus,
  subscribeClaimVerification,
} from "../core/claim-verification";
import { t } from "../core/i18n";
import { store } from "../core/store";
import { queryAccounts, type Account } from "../core/api";

/**
 * 领取校验的账号来源：`/api/session` 已不下发账号数组，改为按领取相关提供商分页查询
 * （与账号页同一入口）。同步 hook 只能读缓存，所以这里在列表刷新后拉一次，
 * 后续同步读哈希表；还没拉到时返回空数组（与原来 session 未就绪时一致）。
 */
const claimAccounts = new Map<string, Account>();
let claimAccountsLoaded = false;
let claimAccountsInflight: Promise<void> | null = null;
const providersSig = (list: string[] | undefined) => (list || []).join(",");

function loadClaimAccounts(providers: string[] | undefined): Promise<void> {
  if (claimAccountsLoaded) return Promise.resolve();
  if (claimAccountsInflight) return claimAccountsInflight;
  claimAccountsInflight = (async () => {
    const wanted =
      providers && providers.length ? providers : ["zcode", "zcode-intl"];
    const rows: Account[] = [];
    for (let offset = 0; offset < 2000;) {
      const page = await queryAccounts({
        providers: wanted,
        pageSize: 200,
        offset,
      });
      const list = page.accounts || [];
      rows.push(...list);
      const total = Number(page.displayTotal ?? page.total ?? 0);
      if (!list.length || offset + list.length >= total) break;
      offset += list.length;
    }
    claimAccounts.clear();
    for (const row of rows) if (row?.id) claimAccounts.set(row.id, row);
    claimAccountsLoaded = true;
  })().finally(() => {
    claimAccountsInflight = null;
  });
  return claimAccountsInflight;
}

export function MobileClaimVerificationNotice() {
  const state = useSyncExternalStore(
    subscribeClaimVerification,
    getClaimVerificationStatus,
  );

  useEffect(() => {
    configureClaimVerificationHost({
      getAccounts: () => [...claimAccounts.values()],
      getProviders: () => store.getState().session?.claimVerificationProviders,
      toast: (text, tone) => store.toast(text, tone),
    });
    return () => configureClaimVerificationHost(null);
  }, []);

  // 账号列表一变（添加 / 登录 / 删除后 store 会重载 session）就作废缓存、补拉一次；
  // 失败不抛给界面：下一次刷新再试
  const accountRev = useSyncExternalStore(
    store.subscribe,
    () =>
      `${store.getState().session?.accounts?.total ?? ""}:${providersSig(store.getState().session?.claimVerificationProviders)}`,
  );
  useEffect(() => {
    claimAccountsLoaded = false;
    void loadClaimAccounts(
      store.getState().session?.claimVerificationProviders,
    ).catch(() => {});
  }, [accountRev]);

  if (!state) return null;
  const submitting = state.phase === "submitting";
  const isZcode = state.provider === "zcode" || state.provider === "zcode-intl";
  const heading = isZcode
    ? t("ZCode 自动领取验证")
    : t("{provider} 领取人机验证", {
        provider: state.providerLabel || state.provider,
      });

  return (
    <div
      role="status"
      aria-live="polite"
      style={{
        position: "fixed",
        left: 16,
        right: 16,
        bottom: "calc(env(safe-area-inset-bottom, 0px) + 76px)",
        zIndex: 2147482900,
        background: "var(--fc-card)",
        border: "1px solid var(--fc-border)",
        borderRadius: 14,
        padding: "12px 14px",
        boxShadow: "0 10px 30px rgba(0, 0, 0, 0.22)",
        display: "flex",
        flexDirection: "column",
        gap: 6,
      }}
    >
      <div style={{ fontSize: 13.5, fontWeight: 700 }}>{heading}</div>
      <div
        style={{
          fontSize: 12,
          color: "var(--fc-text-muted)",
          wordBreak: "break-word",
        }}
      >
        {state.accountName} · {state.planName}
      </div>
      <div style={{ fontSize: 12, color: "var(--fc-text-muted)" }}>
        {submitting
          ? t("验证凭据正在提交，领取结果请查看签到记录")
          : t("正在为本次领取验证；若出现滑块，请手动完成")}
      </div>
      <div>
        <button
          type="button"
          className="fc-btn is-sm"
          disabled={submitting}
          onClick={() => cancelClaimVerification()}
        >
          {t("取消验证")}
        </button>
      </div>
    </div>
  );
}
