// `ci-setup save`, by the launcher of the action this directory is in.
"use strict";
const { given, launch } = require("../index.js");

launch(["save", ...given(["on", "toolchain", "trim", "cache-failure"])], "ci-setup save");
