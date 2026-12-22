const ratios = new Set(["auto", "1:1", "3:4", "9:16", "4:3", "16:9"]);
const cleanText = (value, max) => typeof value === "string" && value.length > 0 &&
  value.length <= max && value.trim() === value &&
  !/[\u0000-\u001f\u007f-\u009f]/u.test(value);
const reject = (code) => ({ decision: "reject", code });
const ignore = Object.freeze({ decision: "ignore" });
const object = (value) => value !== null && typeof value === "object" && !Array.isArray(value);

function apiModels(gateway) {
  if (!object(gateway) || !Array.isArray(gateway.options) ||
      typeof gateway.selection !== "string") return null;
  const models = [];
  for (const entry of gateway.options) {
    if (entry?.vendorPicks !== false) continue;
    const { model, id, providerId } = entry;
    if (!cleanText(providerId, 128) || !/^[\w.-]+$/u.test(providerId) ||
        providerId === "." || providerId === ".." ||
        !cleanText(model, 200) || !/^[\w.-]+(?:\/[\w.-]+)*$/u.test(model) ||
        model.split("/").some((part) => part === "." || part === "..") ||
        id !== `${providerId}/${model}`) continue;
    models.push({ id, model, providerId });
  }
  return models;
}

// 宿主仅传入不含凭据的模型目录摘要。
export function catalog(gateway) {
  if (!cleanText(gateway?.defaultModel, 200)) return reject("invalid_catalog");
  const models = apiModels(gateway);
  if (!models) return reject("invalid_catalog");
  if (gateway.selection.toLowerCase() === "off") return reject("images_off");
  const fixed = gateway.selection !== "";
  const matches = fixed
    ? models.filter((entry) => entry.id.toLowerCase() === gateway.selection.toLowerCase() ||
        (!gateway.selection.includes("/") &&
          entry.model.toLowerCase() === gateway.selection.toLowerCase()))
    : models.filter((entry) => entry.model.toLowerCase() === gateway.defaultModel.toLowerCase());
  if (matches.length !== 1) {
    return reject(fixed ? "binding_unavailable" : "default_unavailable");
  }
  const selected = matches[0];
  return {
    decision: "catalog",
    providerId: selected.providerId,
    model: selected.model,
    models: models.map((entry) => entry.id),
  };
}

function settingsOf(value) {
  if (!object(value)) return null;
  const chosen = value.user_selection ?? {};
  if (!object(chosen)) return null;
  const ratio = chosen.aspect_ratio ?? value.aspect_ratio ?? "auto";
  const count = chosen.image_count ?? value.image_count ?? 1;
  if (!ratios.has(ratio) || !Number.isInteger(count) || count < 1 || count > 4) return null;
  if (count > 1 && chosen.image_count !== count) return null;
  if (chosen.style_label != null && !cleanText(chosen.style_label, 100)) return null;
  if (value.style_id != null && !cleanText(value.style_id, 256)) return null;
  return {
    n: count,
    ...(ratio !== "auto" && { aspectRatio: ratio }),
    ...(value.style_id != null && { styleId: value.style_id }),
    ...(chosen.style_label != null && { styleLabel: chosen.style_label }),
  };
}

// 仅消费归一化摘要，提示词和图片数据留在宿主内。
export function plan(input, mode = "inspect") {
  if (input?.version !== 1 || input.method !== "POST" ||
      input.path !== "/backend-api/f/conversation" || input.role !== "user") return ignore;
  const hints = input.systemHints;
  const explicit = Array.isArray(hints) && hints.includes("picture_v2");
  const edit = input.editKind === "transformation" || input.editKind === "inpainting";
  if (!explicit && !(edit && input.localSource === true)) return ignore;
  if (input.action !== "next") return reject("unsupported_action");
  if (!Array.isArray(hints) || hints.some((hint) => hint !== "picture_v2")) {
    return reject("mixed_intent");
  }
  if (input.editKind != null && !edit) return reject("unsupported_edit");
  if (!Number.isSafeInteger(input.references) || input.references < 0 || input.references > 8 ||
      (edit && input.references === 0) ||
      (input.references > 0 && input.localSource !== true) ||
      input.hasMask !== (input.editKind === "inpainting")) return reject("invalid_assets");
  if (input.unsupportedAttachments !== false) return reject("unsupported_attachment");
  const settings = settingsOf(input.settings ?? {});
  if (!settings) return reject("invalid_settings");
  const configuredModel = this?.model;
  const override = mode !== "fixture" && typeof configuredModel === "string" &&
    configuredModel.trim() !== "" && configuredModel.trim().toLowerCase() !== "auto";
  let target;
  if (override) {
    const models = apiModels(input.gateway);
    if (!models) return reject("invalid_catalog");
    if (input.gateway.selection.toLowerCase() === "off") return reject("images_off");
    const matches = models.filter((entry) => entry.id.toLowerCase() === configuredModel.trim().toLowerCase());
    if (matches.length !== 1) return reject("model_unavailable");
    const selected = matches[0];
    target = {
      providerId: selected.providerId,
      model: selected.model,
      models: models.map((entry) => entry.id),
    };
  } else {
    target = catalog(input.gateway);
    if (target.decision !== "catalog") return target;
  }
  return {
    decision: mode === "route" || mode === "fixture" ? mode : "inspect",
    providerId: target.providerId,
    model: target.model,
    modelOverride: override,
    operation: input.references > 0 ? "edits" : "generations",
    maxAttempts: 1,
    ...settings,
  };
}

export default function activate({ provide, config }) {
  const service = Object.freeze(Object.assign(Object.create(null), {
    catalog,
    plan: (input) => plan.call(config, input, config?.mode),
  }));
  provide("nativeImageRoute.policy.v1", service);
  return Object.create(null);
}
