"use strict";

const assert = require("node:assert/strict");
const models = require("./model-choices.js").CLItalkModels;

assert.deepEqual(models.aliases(), []);
assert.deepEqual(models.sessionChoices(), [{ value: "", label: "預設" }]);

models.apply({ aliases: ["alpha", "", 7, "beta"], defaultModel: "beta", subagentModel: "alpha" });
assert.deepEqual(models.aliases(), ["alpha", "beta"]);
assert.equal(models.defaultModel(), "beta");
assert.equal(models.subagentModel(), "alpha");
assert.deepEqual(models.sessionChoices(), [
  { value: "", label: "預設" },
  { value: "alpha", label: "alpha" },
  { value: "beta", label: "beta" },
]);

models.apply(null);
models.apply({ aliases: "nope", defaultModel: 3 });
assert.deepEqual(models.aliases(), ["alpha", "beta"]);
assert.equal(models.defaultModel(), "beta");

const copy = models.aliases();
copy.push("gamma");
assert.deepEqual(models.aliases(), ["alpha", "beta"]);
