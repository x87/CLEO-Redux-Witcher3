// Builds `changes.txt'. Runs on a tag push, after the version is known.
//
//   VERSION           - release version from Cargo.toml (e.g. 0.17.31492)
//   CLEO_VERSION      - the bundled CLEO Redux version (job env)
//   GITHUB_REF_NAME   - the tag (e.g. v0.17.31492)
//   GITHUB_REPOSITORY - owner/repo, for the asset URLs

const { writeFileSync } = require("fs");
const { EOL } = require("os");

const { VERSION, CLEO_VERSION, GITHUB_REF_NAME, GITHUB_REPOSITORY } = process.env;
const base = "https://github.com/" + GITHUB_REPOSITORY + "/releases/download/" + GITHUB_REF_NAME;

const tag = "v" + VERSION;
const full = "cleo_redux_witcher3-" + tag + "_FULL.zip";
const plugin = "cleo_redux_witcher3-" + tag + ".zip";

const lines = [
  "## Download Instructions",
  "",
  "#### If you install CLEO Redux for the first time:",
  "- Download [" + full + "](" + base + "/" + full + ") (includes CLEO Redux " + CLEO_VERSION + " and Ultimate ASI Loader 9.7 installed as `version.dll`)",
  "",
  "#### If you only need the plugin:",
  "- Download [" + plugin + "](" + base + "/" + plugin + ") (contains ONLY the plugin files, for a game folder that already has CLEO Redux 1.6+ and an ASI loader)",
  "",
  "## Installation",
  "- Unzip the archive to `...\\The Witcher 3\\bin\\x64_dx12\\` (the folder with `witcher3.exe`)",
  "- Put `.ts`/`.js` scripts into `CLEO\\`; they load on a new game or save, and reload when you save the file",
  "- Supported game version: The Witcher 3 v5.0.17.31492 (on other builds the plugin logs `skipped` and stays inactive)",
];

writeFileSync("changes.txt", lines.join(EOL) + EOL, { encoding: "utf-8" });
console.log("changes.txt: " + lines.length + " lines");
