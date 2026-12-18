import { t } from "../i18n";
import { shared, type AccountRecord } from "./accounts-shared";
import type {
  AccountListPage,
  AccountListQuery,
} from "../../../ui-shared/accounts-list";

const details = new Map<
  string,
  { account: AccountRecord; signature: string }
>();
const pending = new Map<string, Promise<AccountRecord>>();
const inflightQueries = new Map<
  string,
  Promise<AccountListPage<AccountRecord>>
>();
const ACCOUNT_QUERY_TIMEOUT_MS = 25_000;
let detailsRevision = 0;
export const accountDetailsRevision = (): number => detailsRevision;

function withQueryTimeout<T>(
  task: Promise<T>,
  timeoutMs = ACCOUNT_QUERY_TIMEOUT_MS,
): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  return Promise.race([
    task,
    new Promise<never>((_, reject) => {
      timer = setTimeout(() => reject(new Error(t("详情读取超时"))), timeoutMs);
    }),
  ]).finally(() => {
    if (timer !== undefined) clearTimeout(timer);
  });
}

export function invalidateAccountDetails(ids: readonly string[]): void {
  let changed = false;
  for (const id of ids) {
    const saved = details.get(id);
    if (!saved || !saved.signature) continue;
    details.set(id, { ...saved, signature: "" });
    changed = true;
  }
  if (changed) detailsRevision++;
}

// 列表索引与详情响应对同一字段的「缺失 / 空串 / null」表示不一致（上游新增字段尤其如此）：
// 不归一化就会让两边指纹永远不相等，每轮都判详情过期 → 无限重拉、重渲染，滚动位置也被顶回顶部。
const signatureValue = (value: unknown): unknown =>
  value === undefined || value === null || value === "" ? null : value;
const signatureOf = (account: AccountRecord): string =>
  JSON.stringify(
    [
      account.updatedAt,
      account.priority,
      account.enabled,
      account.name,
      account.nickname,
      account.displayName,
      account.email,
      account.available,
      account.rateLimits,
      account.routingCooldowns,
      account.needsRelogin,
      account.upstreamCooldownUntil,
      account.upstreamBlockedReason,
    ].map(signatureValue),
  );

export function accountDetailsCurrent(index: AccountRecord): boolean {
  return (
    index.detailsLoaded !== false ||
    details.get(index.id)?.signature === signatureOf(index)
  );
}

export function cachedAccount(index: AccountRecord): AccountRecord {
  if (index.detailsLoaded !== false) return index;
  const saved = details.get(index.id);
  if (!saved) return index;
  const cached = saved.account;
  if (saved.signature === signatureOf(index)) {
    if (
      typeof index.listLimited === "boolean" &&
      cached.listLimited !== index.listLimited
    ) {
      const account = { ...cached, listLimited: index.listLimited };
      details.set(index.id, { ...saved, account });
      return account;
    }
    return cached;
  }
  const updated: AccountRecord = {
    ...cached,
    ...index,
    balanceQuery: cached.balanceQuery,
    detailsLoaded: true,
  };
  for (const key of [
    "rateLimits",
    "routingCooldowns",
    "upstreamCooldownUntil",
    "upstreamBlockedReason",
  ]) {
    if (!Object.prototype.hasOwnProperty.call(index, key)) delete updated[key];
  }
  return updated;
}

export function cacheAccountDetails(
  accounts: AccountRecord[],
): AccountRecord[] {
  return accounts.map((account) => {
    const signature = signatureOf(account);
    const saved = details.get(account.id);
    const fresh =
      saved && signatureOf(saved.account) === signature
        ? saved.account
        : { ...account, detailsLoaded: true };
    if (
      saved &&
      typeof fresh.listLimited !== "boolean" &&
      typeof saved.account.listLimited === "boolean"
    ) {
      fresh.listLimited = saved.account.listLimited;
    }
    details.set(account.id, { account: fresh, signature });
    return fresh;
  });
}

export function pruneAccountDetails(valid: Set<string>): void {
  for (const id of details.keys()) if (!valid.has(id)) details.delete(id);
}

export async function ensureAccountDetails(id: string): Promise<AccountRecord> {
  const index = shared()
    .wbApp?.getState?.()
    ?.accounts?.accounts?.find((account) => account.id === id);
  const saved = details.get(id);
  // 没有列表索引（session 只下发摘要）时，详情接口自己的安排就是唯一事实：
  // 拿列表指纹去比只会让两边永远不相等，每轮都判过期 → 无限重拉。
  if (saved && (!index || saved.signature === signatureOf(index)))
    return saved.account;
  if (index && index.detailsLoaded !== false) return index;
  let task = pending.get(id);
  if (!task) {
    task = Promise.resolve()
      .then(async () => {
        const api = shared().workbuddyDesktop;
        if (!api?.getAccount)
          throw new Error(t("账号详情读取不可用，请更新网关后重试"));
        const account = await withQueryTimeout(api.getAccount(id));
        if (!account || account.id !== id)
          throw new Error(t("账号详情响应异常，请刷新后重试"));
        return cacheAccountDetails([account])[0];
      })
      .finally(() => pending.delete(id));
    pending.set(id, task);
  }
  return task;
}

export async function queryAccountPage(
  query: AccountListQuery,
): Promise<AccountListPage<AccountRecord>> {
  const api = shared().workbuddyDesktop;
  if (!api?.queryAccounts)
    throw new Error(t("账号分页接口不可用，请更新网关后重试"));
  const payload = {
    ...query,
    utcOffsetMinutes: -new Date().getTimezoneOffset(),
  };
  const cacheKey = JSON.stringify(payload);
  const existing = inflightQueries.get(cacheKey);
  if (existing) return existing;
  const task = (async () => {
    const page = await withQueryTimeout(api.queryAccounts(payload));
    if (
      !Array.isArray(page?.accounts) ||
      !Array.isArray(page.groups) ||
      !Number.isFinite(page.total)
    ) {
      throw new Error(t("账号分页响应异常，请刷新后重试"));
    }
    return { ...page, accounts: cacheAccountDetails(page.accounts) };
  })().finally(() => {
    if (inflightQueries.get(cacheKey) === task)
      inflightQueries.delete(cacheKey);
  });
  inflightQueries.set(cacheKey, task);
  return task;
}

/**
 * 补齐一批账号的详情（批量弹窗打开前）。
 *
 * `indexes` 由调用方传**当前分页**的记录：session 摘要已不带全量索引，按它判
 * `detailsLoaded`；一条都没有时才看详情缓存里有没有（有就不必再拉）。
 */
export async function ensureAccountsDetails(
  ids: string[],
  indexes: Iterable<AccountRecord> = [],
): Promise<void> {
  const known = new Map(
    Array.from(indexes, (account) => [account.id, account]),
  );
  const missing = ids.filter((id) => {
    const index = known.get(id);
    return index ? !accountDetailsCurrent(index) : !details.has(id);
  });
  for (let offset = 0; offset < missing.length; offset += 200) {
    await queryAccountPage({
      ids: missing.slice(offset, offset + 200),
      offset: 0,
      pageSize: 200,
    });
  }
}
