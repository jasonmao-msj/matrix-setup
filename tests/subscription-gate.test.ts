import assert from "node:assert/strict";
import test from "node:test";
import {
  SUBSCRIPTION_INSTALLER_PATH,
  SUBSCRIPTION_PATH,
  SUBSCRIPTION_QUOTA_LIMIT_MESSAGE,
  WALLET_RECHARGE_PATH,
  isQuotaErrorText,
  isSubscriptionActionPath,
  isSubscriptionQuotaErrorText,
  sanitizeInstallerActionPath,
} from "../src/setup.ts";

test("前端外链动作路径白名单：放行订阅与钱包相对路径，拒收任意外链与路径穿越", () => {
  assert.equal(sanitizeInstallerActionPath(SUBSCRIPTION_PATH), "/console/subscription");
  assert.equal(
    sanitizeInstallerActionPath(SUBSCRIPTION_INSTALLER_PATH),
    "/console/subscription?from=installer"
  );
  assert.equal(
    sanitizeInstallerActionPath(WALLET_RECHARGE_PATH),
    "/console/wallet?from=installer"
  );
  assert.equal(sanitizeInstallerActionPath("/console"), "/console");
  assert.equal(sanitizeInstallerActionPath("/console/center"), "/console/center");

  assert.equal(isSubscriptionActionPath(SUBSCRIPTION_PATH), true);
  assert.equal(isSubscriptionActionPath(SUBSCRIPTION_INSTALLER_PATH), true);
  assert.equal(isSubscriptionActionPath(WALLET_RECHARGE_PATH), false);

  for (const malicious of [
    "https://evil.example/console/subscription",
    "http://127.0.0.1/console/subscription",
    "//evil.example/console/subscription",
    "/console/subscription?from=evil",
    "/console/subscription/../admin",
    "/admin",
    "javascript:alert(1)",
    "",
    null,
    undefined,
  ]) {
    assert.equal(
      sanitizeInstallerActionPath(malicious),
      null,
      `恶意路径必须拒收: ${String(malicious)}`
    );
  }
});

test("前端错误分类：严格区分订阅配额/时段窗口触顶与模型钱包余额不足，统一使用「订阅」术语", () => {
  assert.ok(SUBSCRIPTION_QUOTA_LIMIT_MESSAGE.includes("订阅"));
  assert.ok(SUBSCRIPTION_QUOTA_LIMIT_MESSAGE.includes("超额使用"));
  assert.ok(!SUBSCRIPTION_QUOTA_LIMIT_MESSAGE.includes("套餐"));

  for (const subMsg of [
    SUBSCRIPTION_QUOTA_LIMIT_MESSAGE,
    "5 小时内的额度已用完，2 小时后恢复。",
    "7 天内的 Claude 额度已用完，3 天后恢复。",
    "本周期的额度已用完，续费后可以继续使用。",
    '{"error":{"code":"quota_reached","message":"window_5h reached"}}',
    '{"error":{"code":"cap_reached","message":"family_cap reached"}}',
  ]) {
    assert.equal(isSubscriptionQuotaErrorText(subMsg), true, `应识别为订阅触顶: ${subMsg}`);
    assert.equal(isQuotaErrorText(subMsg), false, `不应误判为钱包余额不足: ${subMsg}`);
  }

  for (const walletMsg of [
    "当前模型钱包余额不足，前往官网充值满 ¥10 后即可继续",
    "模型钱包余额不足，请在官网充值后继续使用。",
    '{"error":{"code":"payg_empty"}}',
    '{"error":{"type":"insufficient_quota"}}',
  ]) {
    assert.equal(isQuotaErrorText(walletMsg), true, `应识别为钱包余额不足: ${walletMsg}`);
    assert.equal(isSubscriptionQuotaErrorText(walletMsg), false, `不应误判为订阅触顶: ${walletMsg}`);
  }
});
