use axum::{body::Bytes, response::Response};
use serde_json::{json, Value};

use crate::server::{
    core::accounts_list::{self, AccountListQuery},
    errors::management_error,
    http::{ok_json, query_param},
    ServerState,
};

/// 把运行期熔断状态补到账号公开记录上，避免熔断中的账号在界面里显示为正常而路由一直跳过。
fn decorate_breakers(state: &ServerState, value: &mut Value) {
    let facts = state
        .upstream()
        .breaker_facts(crate::server::logging::now_ms());
    if facts.is_empty() {
        return;
    }
    fn apply(account: &mut Value, facts: &std::collections::HashMap<String, (i64, u32)>) {
        let Some(id) = account.get("id").and_then(Value::as_str) else {
            return;
        };
        if let Some((until, failures)) = facts.get(id) {
            account["breakerUntil"] = json!(*until);
            account["breakerFailures"] = json!(*failures);
        }
    }
    match value {
        Value::Array(accounts) => {
            for account in accounts {
                apply(account, &facts);
            }
        }
        Value::Object(object) => {
            if let Some(accounts) = object.get_mut("accounts").and_then(Value::as_array_mut) {
                for account in accounts {
                    apply(account, &facts);
                }
            } else {
                apply(value, &facts);
            }
        }
        _ => {}
    }
}

/// 解析 `page`/`pageSize`：返回 `(pageSize, offset)`。`pageSize` 缺省 50、`page` 缺省 1；
/// 两者都必须合法（`page >= 1`、`pageSize` 1..=200），非法时返回可直接回给用户的错误文案。
fn page_params(query: &str) -> Result<(usize, usize), String> {
    let size = match query_param(query, "pageSize") {
        Some(value) => value
            .parse::<usize>()
            .map_err(|_| "每页账号数量无效".to_string())?,
        None => 50,
    };
    if !(1..=200).contains(&size) {
        return Err("每页账号数量必须是 1~200".to_string());
    }
    let page = match query_param(query, "page") {
        Some(value) => value
            .parse::<usize>()
            .map_err(|_| "账号页码无效".to_string())?,
        None => 1,
    };
    if page == 0 {
        return Err("账号页码必须大于等于 1".to_string());
    }
    let offset = page
        .checked_sub(1)
        .and_then(|page| page.checked_mul(size))
        .ok_or_else(|| "账号分页位置超出范围".to_string())?;
    Ok((size, offset))
}

pub fn list(state: &ServerState, query: &str) -> Response {
    if query_param(query, "view").as_deref() == Some("index") {
        let expected_icons_rev = query_param(query, "iconsRev").filter(|value| !value.is_empty());
        return crate::server::core::blocking::in_place(|| {
            let mut snapshot = accounts_list::summary(state.store());
            snapshot["accountFeatures"] = super::session::account_features();
            snapshot["providerGroups"] = json!(*crate::server::config::provider_groups_settings());
            let (icons, icons_rev) = crate::server::core::plugin_host::provider_icons_with_rev();
            snapshot["providerIconsRev"] = json!(icons_rev);
            if expected_icons_rev.as_deref() == Some(icons_rev.as_str()) {
                snapshot["providerIconsUnchanged"] = Value::Bool(true);
            } else {
                snapshot["providerIcons"] = icons;
            }
            snapshot["desktopLaunch"] =
                crate::server::core::plugin_host::wasm::desktop_launch::summaries();
            snapshot["desktopLaunchHost"] =
                crate::server::core::plugin_host::wasm::desktop_launch::host_status();
            decorate_breakers(state, &mut snapshot);
            ok_json(snapshot)
        });
    }
    let (size, offset) = match query_param(query, "limit") {
        Some(size) => {
            let Ok(size) = size.parse::<usize>() else {
                return management_error(400, "每页账号数量无效");
            };
            if !(1..=200).contains(&size) {
                return management_error(400, "每页账号数量必须是 1~200");
            }
            let offset = match query_param(query, "offset") {
                Some(value) => match value.parse::<usize>() {
                    Ok(value) => value,
                    Err(_) => return management_error(400, "账号分页位置无效"),
                },
                None => 0,
            };
            (size, offset)
        }
        // page/pageSize：与 limit/offset 同一套分页逻辑，只是换算成 (pageSize, offset)。
        None if query_param(query, "pageSize").is_some()
            || query_param(query, "page").is_some() =>
        {
            match page_params(query) {
                Ok(pair) => pair,
                Err(message) => return management_error(400, message),
            }
        }
        None => {
            return crate::server::core::blocking::in_place(|| {
                let mut accounts = state.store().list_visible_accounts();
                decorate_breakers(state, &mut accounts);
                ok_json(accounts)
            });
        }
    };
    let filter = AccountListQuery {
        page_size: size,
        offset,
        q: query_param(query, "q").unwrap_or_default(),
        providers: query_param(query, "provider")
            .filter(|value| value != "all")
            .into_iter()
            .collect(),
        enabled: query_param(query, "enabled").unwrap_or_default(),
        limit: query_param(query, "limitState").unwrap_or_default(),
        ..Default::default()
    };
    crate::server::core::blocking::in_place(|| {
        let mut page = accounts_list::page(state.store(), &filter, false);
        decorate_breakers(state, &mut page);
        ok_json(page)
    })
}

pub fn query(state: &ServerState, body: &Bytes, ids_only: bool) -> Response {
    let filter = match serde_json::from_slice::<AccountListQuery>(body) {
        Ok(filter) => filter,
        Err(_) => return management_error(400, "账号筛选参数无效"),
    };
    if !(1..=200).contains(&filter.page_size)
        || filter.q.len() > 4096
        || filter
            .ids
            .iter()
            .chain(&filter.providers)
            .chain(&filter.collapsed)
            .any(|id| id.len() > 512)
    {
        return management_error(400, "账号分页或筛选参数超出范围");
    }
    crate::server::core::blocking::in_place(|| {
        let mut page = accounts_list::page(state.store(), &filter, ids_only);
        decorate_breakers(state, &mut page);
        ok_json(page)
    })
}

pub fn detail(state: &ServerState, id: &str) -> Response {
    match state.store().public_account_by_id(id) {
        Some(mut account) => {
            account["detailsLoaded"] = Value::Bool(true);
            decorate_breakers(state, &mut account);
            ok_json(account)
        }
        None => management_error(404, "账号不存在，请刷新后重试"),
    }
}

#[cfg(test)]
mod tests {
    use super::page_params;

    #[test]
    fn page_params_defaults_and_offsets() {
        assert_eq!(page_params(""), Ok((50, 0)));
        assert_eq!(page_params("page=3"), Ok((50, 100)));
        assert_eq!(page_params("pageSize=20&page=2"), Ok((20, 20)));
        assert_eq!(page_params("pageSize=200"), Ok((200, 0)));
    }

    #[test]
    fn page_params_reject_invalid_values() {
        assert!(page_params("page=0").is_err());
        assert!(page_params("pageSize=0").is_err());
        assert!(page_params("pageSize=500").is_err());
        assert!(page_params("page=abc").is_err());
        assert!(page_params("pageSize=abc").is_err());
        assert!(page_params("page=18446744073709551615&pageSize=200").is_err());
    }
}
