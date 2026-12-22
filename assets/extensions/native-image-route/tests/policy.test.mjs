import assert from "node:assert/strict";
import test from "node:test";
import { catalog, plan } from "../backend/policy.mjs";

const gateway = {
  selection: "",
  defaultModel: "gpt-image-2",
  options: [
    { id: "test-api/gpt-image-2", model: "gpt-image-2", providerId: "test-api", vendorPicks: false },
    { id: "other/other-image", model: "other-image", providerId: "other", vendorPicks: false },
    { id: "test-api/picked-image", model: "picked-image", providerId: "test-api", vendorPicks: true },
  ],
};

const summary = (overrides = {}) => ({
  version: 1,
  method: "POST",
  path: "/backend-api/f/conversation",
  role: "user",
  action: "next",
  systemHints: ["picture_v2"],
  references: 0,
  localSource: false,
  hasMask: false,
  unsupportedAttachments: false,
  settings: {},
  gateway,
  ...overrides,
});

test("模型目录只选取可用 API 模型并排除服务端自选项", () => {
  assert.deepEqual(catalog(gateway), {
    decision: "catalog",
    providerId: "test-api",
    model: "gpt-image-2",
    models: ["test-api/gpt-image-2", "other/other-image"],
  });
  assert.deepEqual(
    catalog({ ...gateway, selection: "other/other-image" }),
    {
      decision: "catalog",
      providerId: "other",
      model: "other-image",
      models: ["test-api/gpt-image-2", "other/other-image"],
    },
  );
  assert.equal(catalog({ ...gateway, selection: "off" }).code, "images_off");
});

test("同名模型必须明确选择 API 绑定，不能隐式切换", () => {
  const shared = {
    ...gateway,
    options: [
      ...gateway.options,
      {
        id: "alternate-api/gpt-image-2",
        model: "gpt-image-2",
        providerId: "alternate-api",
        vendorPicks: false,
      },
    ],
  };
  assert.equal(catalog(shared).code, "default_unavailable");
  assert.equal(catalog({ ...shared, selection: "gpt-image-2" }).code, "binding_unavailable");
  const selected = catalog({ ...shared, selection: "alternate-api/gpt-image-2" });
  assert.equal(selected.decision, "catalog");
  assert.equal(selected.providerId, "alternate-api");
  assert.equal(selected.model, "gpt-image-2");
});

test("只路由明确标记的原生图片操作", () => {
  assert.equal(plan(summary({ systemHints: [] }), "route").decision, "ignore");
  assert.deepEqual(
    plan(summary({ settings: { user_selection: { aspect_ratio: "3:4" } } }), "route"),
    {
      decision: "route",
      providerId: "test-api",
      model: "gpt-image-2",
      modelOverride: false,
      operation: "generations",
      maxAttempts: 1,
      n: 1,
      aspectRatio: "3:4",
    },
  );
});

test("可以固定选择目录中的可用 API 图片模型", () => {
  const result = plan.call(
    { model: "other/other-image" },
    summary(),
    "route",
  );
  assert.equal(result.decision, "route");
  assert.equal(result.providerId, "other");
  assert.equal(result.model, "other-image");
  assert.equal(result.modelOverride, true);
});

test("固定覆盖不依赖可用性缺失的全局默认模型", () => {
  const result = plan.call(
    { model: "other/other-image" },
    summary({
      gateway: {
        ...gateway,
        defaultModel: "gpt-image-2",
        options: [gateway.options[1]],
      },
    }),
    "route",
  );
  assert.equal(result.decision, "route");
  assert.equal(result.providerId, "other");
  assert.equal(result.model, "other-image");
});

test("同名模型存在多个供应商时固定完整绑定仍可用", () => {
  const shared = {
    ...gateway,
    options: [
      ...gateway.options,
      {
        id: "alternate-api/gpt-image-2",
        model: "gpt-image-2",
        providerId: "alternate-api",
        vendorPicks: false,
      },
    ],
  };
  const result = plan.call(
    { model: "alternate-api/gpt-image-2" },
    summary({ gateway: shared }),
    "route",
  );
  assert.equal(result.decision, "route");
  assert.equal(result.providerId, "alternate-api");
  assert.equal(result.model, "gpt-image-2");
});

test("固定模型使用目录中的规范大小写", () => {
  const result = plan.call(
    { model: "OTHER/OTHER-IMAGE" },
    summary(),
    "route",
  );
  assert.equal(result.providerId, "other");
  assert.equal(result.model, "other-image");
});

test("固定模型大小写不敏感匹配必须唯一", () => {
  const result = plan.call(
    { model: "other/other-image" },
    summary({
      gateway: {
        ...gateway,
        options: [
          ...gateway.options,
          {
            id: "OTHER/OTHER-IMAGE",
            providerId: "OTHER",
            model: "OTHER-IMAGE",
            vendorPicks: false,
          },
        ],
      },
    }),
    "route",
  );
  assert.equal(result.decision, "reject");
  assert.equal(result.code, "model_unavailable");
});

test("编辑请求必须使用归属本地的参考图片", () => {
  assert.equal(plan(summary({
    systemHints: [],
    editKind: "inpainting",
    localSource: true,
    hasMask: true,
    references: 2,
  }), "fixture").operation, "edits");
  assert.equal(plan(summary({
    systemHints: [],
    editKind: "inpainting",
    localSource: true,
    hasMask: false,
    references: 2,
  }), "route").code, "invalid_assets");
});

test("拒绝非法数量、混合意图和未绑定模型", () => {
  assert.equal(plan(summary({
    settings: { user_selection: { image_count: 5 } },
  }), "route").code, "invalid_settings");
  assert.equal(plan(summary({ systemHints: ["picture_v2", "search"] }), "route").code, "mixed_intent");
  assert.equal(plan(summary({
    gateway: { ...gateway, selection: "missing/image-model" },
  }), "route").code, "binding_unavailable");
});

test("离线夹具模式不能转成真实 API 请求", () => {
  assert.equal(plan(summary(), "fixture").decision, "fixture");
  assert.equal(
    plan.call({ model: "other/other-image" }, summary(), "fixture").decision,
    "fixture",
  );
  assert.equal(plan(summary(), "unexpected").decision, "inspect");
  assert.equal(plan(summary(), "inspect").decision, "inspect");
});
