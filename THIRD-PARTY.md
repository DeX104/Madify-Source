# Third-party code and data

The ad blocker uses [`adblock`](https://github.com/brave/adblock-rust), the engine of the Brave browser, © Brave Software, under the [Mozilla Public License 2.0](https://www.mozilla.org/MPL/2.0/). While Madify runs, it downloads the filter lists that Brave turns on by default (`filter_lists/list_catalog.json` in [brave/adblock-resources](https://github.com/brave/adblock-resources)) from their publishers. They are not part of this repository.

`assets/ublock.json` holds the scriptlets and replacement files of [uBlock Origin](https://github.com/gorhill/uBlock), © Raymond Hill and contributors, taken from [Brave's copy](https://github.com/brave/uBlock) by `tools/scriptlets.mjs`. It is licensed under the [GNU General Public License 3.0](https://www.gnu.org/licenses/gpl-3.0.html), not under the MIT License. The file is built into `Madify.exe`, so anyone who hands out the program has to consider the terms of the GPL.

`src/plexo.rs` and the page in `assets/plexo` follow the design of [Plexo](https://github.com/anmolkapil/plexo), © 2026 Anmol Kapil, MIT License. Its two fonts are in the same folder: [Manrope](https://github.com/davelab6/manrope) and [Roboto Mono](https://github.com/googlefonts/RobotoMono), both under the [SIL Open Font License 1.1](https://openfontlicense.org/).

Torrents are downloaded with [`librqbit`](https://github.com/ikatson/rqbit), © Igor Katson, Apache License 2.0.

`assets/blocker.zip` is made from [EasyList and EasyPrivacy](https://easylist.to/), © The EasyList authors. It was converted to another format by `tools/filters.py`, together with the rules in `tools/extra.txt`. The package is licensed under [Creative Commons Attribution-ShareAlike 3.0](https://creativecommons.org/licenses/by-sa/3.0/), not under the MIT License that covers Madify's source code.
