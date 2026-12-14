// 模型選單的資料來源：可選的 claude 模型別名與預設模型都由後端 /api/config 的 models 提供。
(function (global) {
  "use strict";

  const current = {
    aliases: [],
    defaultModel: "",
    subagentModel: "",
  };

  // 套用後端回傳的 models 物件；欄位缺漏或型別不對就保留原值。
  function apply(models) {
    if (!models || typeof models !== "object") return;
    if (Array.isArray(models.aliases)) {
      current.aliases = models.aliases.filter((alias) => typeof alias === "string" && alias);
    }
    if (typeof models.defaultModel === "string") current.defaultModel = models.defaultModel;
    if (typeof models.subagentModel === "string") current.subagentModel = models.subagentModel;
  }

  // 可選的模型別名（複本）。
  function aliases() {
    return current.aliases.slice();
  }

  // 主 agent 的預設模型。
  function defaultModel() {
    return current.defaultModel;
  }

  // 工具子 agent 的預設模型。
  function subagentModel() {
    return current.subagentModel;
  }

  // session 模型下拉選單：第一項是「預設」，其後是每個別名。
  function sessionChoices() {
    return [{ value: "", label: "預設" }].concat(
      current.aliases.map((alias) => ({ value: alias, label: alias })),
    );
  }

  global.CLItalkModels = { apply, aliases, defaultModel, subagentModel, sessionChoices };
})(typeof window !== "undefined" ? window : this);
