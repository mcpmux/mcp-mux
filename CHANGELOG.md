# Changelog

## [0.8.0](https://github.com/mcpmux/mcp-mux/compare/v0.7.0...v0.8.0) (2026-12-30)


### Features

* add Antigravity to connect grid and workspace installer ([#292](https://github.com/mcpmux/mcp-mux/issues/292)) ([4f8ad08](https://github.com/mcpmux/mcp-mux/commit/4f8ad08cb2e114cf5d795f6c2a82095d14ce3b00))
* **cli:** add native Windows support via named pipes ([#298](https://github.com/mcpmux/mcp-mux/issues/298)) ([d64f113](https://github.com/mcpmux/mcp-mux/commit/d64f11360898230db7138502e34658a7673f9874))
* **credentials:** central credential profiles and secrets store ([#227](https://github.com/mcpmux/mcp-mux/issues/227)) ([#299](https://github.com/mcpmux/mcp-mux/issues/299)) ([e6c8f35](https://github.com/mcpmux/mcp-mux/commit/e6c8f3511cf57d85e2b74baae4acb4dc3063241a))
* **daemon:** doctor reports data and log directories other users can read ([#282](https://github.com/mcpmux/mcp-mux/issues/282)) ([050791a](https://github.com/mcpmux/mcp-mux/commit/050791a3398f3a7639fee8951a7faf578a6d145b))
* **daemon:** doctor reports where the master key lives ([#286](https://github.com/mcpmux/mcp-mux/issues/286)) ([9f102d8](https://github.com/mcpmux/mcp-mux/commit/9f102d8c1368bda6e5f583a2b8f8afebe7630673))
* **library:** add private server library with logo picker and Space import ([#304](https://github.com/mcpmux/mcp-mux/issues/304)) ([7146cfb](https://github.com/mcpmux/mcp-mux/commit/7146cfb16865e2a8461a5cc3b43effd607ff2a35))
* **oauth:** send McpMux's logo in client registration and keep the client secret ([#252](https://github.com/mcpmux/mcp-mux/issues/252)) ([371afc5](https://github.com/mcpmux/mcp-mux/commit/371afc54fe0580bd44c061b3018689cb85010650))
* **oauth:** support pre-registered OAuth client credentials ([#308](https://github.com/mcpmux/mcp-mux/issues/308)) ([c1d562a](https://github.com/mcpmux/mcp-mux/commit/c1d562af6ed47ea935a82fbc158cc0e5aa5ff491))
* **registry:** verify the bundle signature once a registry key is pinned ([#290](https://github.com/mcpmux/mcp-mux/issues/290)) ([f738812](https://github.com/mcpmux/mcp-mux/commit/f7388120f81eff3afa98f30f0c29a7146ef0abc7))
* **servers:** reuse credential from another install when configuring a new server ([#227](https://github.com/mcpmux/mcp-mux/issues/227)) ([#297](https://github.com/mcpmux/mcp-mux/issues/297)) ([95773b2](https://github.com/mcpmux/mcp-mux/commit/95773b2b843dee611a159629e641d9254be8d2b2))


### Bug Fixes

* **ci:** pin ubuntu-24.04 for E2E jobs and satisfy Rust 1.100 clippy ([#307](https://github.com/mcpmux/mcp-mux/issues/307)) ([dcbfa0d](https://github.com/mcpmux/mcp-mux/commit/dcbfa0d850d2b2b88722f5cf007e18fcb8b21971))
* **daemon,cli:** keep secrets off the control socket and confirm imports ([#274](https://github.com/mcpmux/mcp-mux/issues/274)) ([5134325](https://github.com/mcpmux/mcp-mux/commit/51343251bae7174f63a665da47300b700e9f13f1))
* **daemon:** keep imported env and header values out of the Space file ([#289](https://github.com/mcpmux/mcp-mux/issues/289)) ([df8fb6f](https://github.com/mcpmux/mcp-mux/commit/df8fb6fddc44dbe135d1bf6d31112233335eb234))
* **deps:** security updates within current major versions ([#258](https://github.com/mcpmux/mcp-mux/issues/258)) ([60369ac](https://github.com/mcpmux/mcp-mux/commit/60369acb1a7f097d58e564547f9c2d22b57e76e1))
* **deps:** upgrade rmcp to 3.12, process-wrap to 11, and rustls to 0.23.48 ([#260](https://github.com/mcpmux/mcp-mux/issues/260)) ([bb065e2](https://github.com/mcpmux/mcp-mux/commit/bb065e2622eda7593a0f67d4d4bb1b0828ff6665))
* **desktop:** don't follow symlinks when writing workspace app configs ([#271](https://github.com/mcpmux/mcp-mux/issues/271)) ([6920eb6](https://github.com/mcpmux/mcp-mux/commit/6920eb641c9f4371f17ce5f6d9d89058c85c458b))
* **desktop:** lock down what the app window can load ([#263](https://github.com/mcpmux/mcp-mux/issues/263)) ([338994c](https://github.com/mcpmux/mcp-mux/commit/338994cad91727ae06710d425490ef77c4baf0f0))
* **gateway:** advertise the loopback name the client used ([#314](https://github.com/mcpmux/mcp-mux/issues/314)) ([852faa2](https://github.com/mcpmux/mcp-mux/commit/852faa2f63228fbaf1b5bc740ab5eeba42e9612e))
* **gateway:** cap what one MCP server can list and coalesce its change notifications ([#281](https://github.com/mcpmux/mcp-mux/issues/281)) ([319371c](https://github.com/mcpmux/mcp-mux/commit/319371ce251d86792beba9cac1967c5fc2f649ad))
* **gateway:** keep each connection inside the Spaces it may use ([#266](https://github.com/mcpmux/mcp-mux/issues/266)) ([abac3d0](https://github.com/mcpmux/mcp-mux/commit/abac3d0caff4f058f4dc50f656154fa349dddbfc))
* **gateway:** keep web pages off the HTTP API and limit metadata fetches ([#262](https://github.com/mcpmux/mcp-mux/issues/262)) ([42bb0bd](https://github.com/mcpmux/mcp-mux/commit/42bb0bdb78c28a05bc46389642e477cd306a147c))
* **gateway:** scrub a stdio server's own secrets from its stderr log ([#280](https://github.com/mcpmux/mcp-mux/issues/280)) ([459304e](https://github.com/mcpmux/mcp-mux/commit/459304ec7a63d15a8908869cbd4ebbfab6a6dc60))
* **gateway:** stop stdio servers' children with them and cap inputs ([#275](https://github.com/mcpmux/mcp-mux/issues/275)) ([c57bb1a](https://github.com/mcpmux/mcp-mux/commit/c57bb1a9ea1a90f0e841331ce7d4dd03a436947a))
* **logs:** read server logs from the Space being viewed ([#251](https://github.com/mcpmux/mcp-mux/issues/251)) ([603b317](https://github.com/mcpmux/mcp-mux/commit/603b3174770798022dd31bb9059220b2a3eb5b2e))
* **meta-tools:** show what an approval changes and apply only that ([#270](https://github.com/mcpmux/mcp-mux/issues/270)) ([4d49f51](https://github.com/mcpmux/mcp-mux/commit/4d49f51cfb89fe6fd718299f34efdfd8c97a9b66))
* never leave inbound auth off on an exposed gateway ([#267](https://github.com/mcpmux/mcp-mux/issues/267)) ([3a320f8](https://github.com/mcpmux/mcp-mux/commit/3a320f847796b1ae7a9273cd2da62c88d3b30909))
* **oauth:** keep consent redirects to app and web callbacks ([#264](https://github.com/mcpmux/mcp-mux/issues/264)) ([3e9c134](https://github.com/mcpmux/mcp-mux/commit/3e9c134b08b726aa1de8c6c2d1a065b4dc4ce4ac))
* **oauth:** keep consent requests and authorization codes apart ([#259](https://github.com/mcpmux/mcp-mux/issues/259)) ([84abdf9](https://github.com/mcpmux/mcp-mux/commit/84abdf9e638a1bd081910d6b163cd99dd36da3a3))
* **oauth:** only follow https endpoints from MCP server metadata ([#268](https://github.com/mcpmux/mcp-mux/issues/268)) ([b6a7cff](https://github.com/mcpmux/mcp-mux/commit/b6a7cffb20d9b2b666bcc153515fb28c46946c23))
* **oauth:** rotate inbound refresh tokens and revoke a family on reuse ([#283](https://github.com/mcpmux/mcp-mux/issues/283)) ([081c1a1](https://github.com/mcpmux/mcp-mux/commit/081c1a115609cb1897cba84e45ed61b33a2a1ee7))
* **oauth:** tighten tokens, registration and errors on the inbound server ([#261](https://github.com/mcpmux/mcp-mux/issues/261)) ([4f543ab](https://github.com/mcpmux/mcp-mux/commit/4f543abc2e8292a83ce75d42a5722692f0555374))
* **registry:** show what a server runs and never auto-run the live registry ([#277](https://github.com/mcpmux/mcp-mux/issues/277)) ([b632141](https://github.com/mcpmux/mcp-mux/commit/b632141f87b2524c180b5037533c0c78989dff95))
* **release:** avoid SIGPIPE when extracting changelog section ([#309](https://github.com/mcpmux/mcp-mux/issues/309)) ([30860d0](https://github.com/mcpmux/mcp-mux/commit/30860d0046017d557f75fe61b0de8dc90a892651))
* **routing:** retry only real auth failures and refuse ambiguous names ([#269](https://github.com/mcpmux/mcp-mux/issues/269)) ([44f3632](https://github.com/mcpmux/mcp-mux/commit/44f36325bf3c5ec9195d8d49750a380711e7b812))
* **runtime:** never replace the master key the data is encrypted with ([#273](https://github.com/mcpmux/mcp-mux/issues/273)) ([4fd5944](https://github.com/mcpmux/mcp-mux/commit/4fd5944e8d949de3bd33bf1c1ea020ec9eb57912))
* **runtime:** owner-only data directory and quieter, redacted logs ([#272](https://github.com/mcpmux/mcp-mux/issues/272)) ([de3e490](https://github.com/mcpmux/mcp-mux/commit/de3e490b5c54f9853448ed1bb327690946f78f4e))
* **storage:** bind stored ciphertexts to their row ([#285](https://github.com/mcpmux/mcp-mux/issues/285)) ([97724f0](https://github.com/mcpmux/mcp-mux/commit/97724f095222163707054ae876f02295f4b49697))
* **storage:** encrypt server env, header and argument overrides at rest ([#276](https://github.com/mcpmux/mcp-mux/issues/276)) ([dfa19aa](https://github.com/mcpmux/mcp-mux/commit/dfa19aaf9a7dc46bd45da8092fb98c97cc7e5e46))
* **storage:** encrypt the Secret Service session that carries the master key ([#288](https://github.com/mcpmux/mcp-mux/issues/288)) ([f84fe54](https://github.com/mcpmux/mcp-mux/commit/f84fe5413cdf1210462249f3c409fa513a3bc272))
* **storage:** erase deleted credentials and describe the crypto as it is ([#278](https://github.com/mcpmux/mcp-mux/issues/278)) ([61f77fe](https://github.com/mcpmux/mcp-mux/commit/61f77fe14e8d84124c05320164282da7b96a0f29))
* **workspaces:** don't raise the window when "Ask to map new folders" is off ([#294](https://github.com/mcpmux/mcp-mux/issues/294)) ([2e6a5b9](https://github.com/mcpmux/mcp-mux/commit/2e6a5b925eb4b2df1ffb292b1216101aef872f0c))

## [0.7.0](https://github.com/mcpmux/mcp-mux/compare/v0.6.0...v0.7.0) (2026-10-07)


### Features

* **servers:** let users sort the installed-servers list ([#246](https://github.com/mcpmux/mcp-mux/issues/246)) ([e763af5](https://github.com/mcpmux/mcp-mux/commit/e763af5bcce5a23712b9449d4c122a4820fbed00))
* **spaces:** rename a Space from the desktop UI ([#245](https://github.com/mcpmux/mcp-mux/issues/245)) ([8a4b9c2](https://github.com/mcpmux/mcp-mux/commit/8a4b9c2169af42db39b0774f00b894fc4e79b470))


### Bug Fixes

* add Basic auth variant to AuthConfig for bundle deserialization ([#248](https://github.com/mcpmux/mcp-mux/issues/248)) ([c725645](https://github.com/mcpmux/mcp-mux/commit/c7256457acbd385be3428ff490ad209470e76b84))
* **release:** keep Cargo.lock in step with release versions ([#247](https://github.com/mcpmux/mcp-mux/issues/247)) ([3fc01f4](https://github.com/mcpmux/mcp-mux/commit/3fc01f4d921c19daab949b77ad6bb97ad10d7d33))

## [0.6.0](https://github.com/mcpmux/mcp-mux/compare/v0.5.0...v0.6.0) (2026-10-06)


### Features

* API-key inbound auth for headless/remote MCP clients (P1/3) ([#201](https://github.com/mcpmux/mcp-mux/issues/201)) ([4b5a9bc](https://github.com/mcpmux/mcp-mux/commit/4b5a9bcc73bc301ee7b9591079d7b1166049177a))
* **gateway:** optional network access — bind 0.0.0.0 for LAN sharing ([#200](https://github.com/mcpmux/mcp-mux/issues/200)) ([9e481e7](https://github.com/mcpmux/mcp-mux/commit/9e481e71b5857d9f67b62a811694034bed3a4400))
* generalized client→Space/FeatureSet mappings + lock-confine (P2/3) ([#202](https://github.com/mcpmux/mcp-mux/issues/202)) ([2913ecb](https://github.com/mcpmux/mcp-mux/commit/2913ecb8098044734ea7ee105533d97834f6c956))
* **headless:** add mcpmux-runtime, mcpmuxd daemon and read-only CLI ([#231](https://github.com/mcpmux/mcp-mux/issues/231)) ([5d1f34c](https://github.com/mcpmux/mcp-mux/commit/5d1f34ca0d0f4c06635c55c16d60ebd3d52dd602))
* Mapping/Clients rename + non-localhost consent note (P3/3) ([#203](https://github.com/mcpmux/mcp-mux/issues/203)) ([87df4a2](https://github.com/mcpmux/mcp-mux/commit/87df4a26fb13e159c09ea8d920c3ce01050c7488))
* **oauth:** identify McpMux with a Client ID Metadata Document for outbound OAuth ([#235](https://github.com/mcpmux/mcp-mux/issues/235)) ([744a47a](https://github.com/mcpmux/mcp-mux/commit/744a47a343a767e2e13995c75439402764dc1185))
* **onboarding:** install, connect, use — auto Starter, auth off on loopback, browser block, [@mux](https://github.com/mux) showcase ([#243](https://github.com/mcpmux/mcp-mux/issues/243)) ([2f153a3](https://github.com/mcpmux/mcp-mux/commit/2f153a3248fe907835cbe2f1832994fa8bedfa6b))
* support configurable public gateway base URL ([#192](https://github.com/mcpmux/mcp-mux/issues/192)) ([6f81378](https://github.com/mcpmux/mcp-mux/commit/6f81378384ed37cf254d7b8711199404a848ca3f))
* **ui:** show clients by name and connect Clients → Mapping → FeatureSets ([#238](https://github.com/mcpmux/mcp-mux/issues/238)) ([f0ae845](https://github.com/mcpmux/mcp-mux/commit/f0ae8453d0d55858dd47b86eeaec8add3d0aa94d))
* **workspaces:** add Codex to "Connect apps to this folder" ([#236](https://github.com/mcpmux/mcp-mux/issues/236)) ([226d441](https://github.com/mcpmux/mcp-mux/commit/226d441ad6ec071da8fcc5da109c9929d903b13e))


### Bug Fixes

* avoid synthetic connecting state for enabled servers ([#196](https://github.com/mcpmux/mcp-mux/issues/196)) ([80045c6](https://github.com/mcpmux/mcp-mux/commit/80045c61e9ea2e92a035ab59f6d0adbad33175e0))
* filter invalid DCR redirect URIs ([#193](https://github.com/mcpmux/mcp-mux/issues/193)) ([187b57c](https://github.com/mcpmux/mcp-mux/commit/187b57c31f68519dd536ee8e576cbae0b9a2cf08))
* **gateway:** preserve structured tool results ([#206](https://github.com/mcpmux/mcp-mux/issues/206)) ([6bd8220](https://github.com/mcpmux/mcp-mux/commit/6bd822063dc11ff00bf90af18e6d426e37abb84e))
* **gateway:** restore disabled auth on auto-start ([#205](https://github.com/mcpmux/mcp-mux/issues/205)) ([460da1f](https://github.com/mcpmux/mcp-mux/commit/460da1f2b81cb9aad403392d32d3caa2856b8a92))
* **linux:** fall back to Mesa software rendering when the GPU can't start EGL ([#240](https://github.com/mcpmux/mcp-mux/issues/240)) ([076f8bb](https://github.com/mcpmux/mcp-mux/commit/076f8bbb0968f760b955699be7b5350cafa9a2cb))
* make feature discovery capability-aware and bounded ([#194](https://github.com/mcpmux/mcp-mux/issues/194)) ([c2a1569](https://github.com/mcpmux/mcp-mux/commit/c2a156974004e113b4368dada41411e61c8205f1))
* restore titlebar drag region without breaking controls ([#197](https://github.com/mcpmux/mcp-mux/issues/197)) ([47c787c](https://github.com/mcpmux/mcp-mux/commit/47c787cf95b1c36e99673596170666252c59f114))
* sync custom server config saves immediately ([#195](https://github.com/mcpmux/mcp-mux/issues/195)) ([536a4ce](https://github.com/mcpmux/mcp-mux/commit/536a4ceb7e4ad32549f870145557d00fe790cb2e))
* **windows:** terminate gateway child process trees on exit ([#229](https://github.com/mcpmux/mcp-mux/issues/229)) ([473e8dc](https://github.com/mcpmux/mcp-mux/commit/473e8dcdb77851272873696c9991ca0ecf82b42f))

## [0.5.0](https://github.com/mcpmux/mcp-mux/compare/v0.4.0...v0.5.0) (2026-06-25)


### Features

* per-workspace routing via X-Mcpmux-Workspace header + guided folder setup ([#182](https://github.com/mcpmux/mcp-mux/issues/182)) ([e2ec055](https://github.com/mcpmux/mcp-mux/commit/e2ec0558eada73407addc57902d9f13763cc8aec))
* **ui:** opencode global connect + client icons ([#184](https://github.com/mcpmux/mcp-mux/issues/184)) ([669e99f](https://github.com/mcpmux/mcp-mux/commit/669e99f2df3d85bbdd33427f0a96bd8e0048c7c3))


### Bug Fixes

* **gateway:** truly no-auth when inbound auth is disabled (no OAuth advertising) ([#187](https://github.com/mcpmux/mcp-mux/issues/187)) ([3e617fd](https://github.com/mcpmux/mcp-mux/commit/3e617fd876360f097fbffa96e21ce1fb90013fea))
* **oauth:** de-duplicate deep-link handling + quiet status-poll log ([#189](https://github.com/mcpmux/mcp-mux/issues/189)) ([9dd7b58](https://github.com/mcpmux/mcp-mux/commit/9dd7b58a23cef1f7f6a5ce53cab20750270c1a26))
* **storage:** drop a deleted FeatureSet from workspace bindings ([#186](https://github.com/mcpmux/mcp-mux/issues/186)) ([5598451](https://github.com/mcpmux/mcp-mux/commit/559845193aae3bc5bffff1e41758ffce1c083625))
* **ui:** scroll-to + flash the target Settings section on every redirect ([#190](https://github.com/mcpmux/mcp-mux/issues/190)) ([e032c9b](https://github.com/mcpmux/mcp-mux/commit/e032c9bc2e5a99ea64df4a4af215c5a29153af52))
* **ui:** show official opencode logo in the Apps tab ([#185](https://github.com/mcpmux/mcp-mux/issues/185)) ([608a841](https://github.com/mcpmux/mcp-mux/commit/608a841b1b0d058e055ff2ff0ba6cc37ed921a33))

## [0.4.0](https://github.com/mcpmux/mcp-mux/compare/v0.3.0...v0.4.0) (2026-06-19)


### Features

* [@mux](https://github.com/mux) UX + Windows updater fix + minimal-first optimization ([#171](https://github.com/mcpmux/mcp-mux/issues/171)) ([a215012](https://github.com/mcpmux/mcp-mux/commit/a215012ccd37388ffc6d802452e2fe03c9ce1ea5))
* **featureset:** protect Starter from deletion + clarify mapping popup ([#176](https://github.com/mcpmux/mcp-mux/issues/176)) ([163ee0b](https://github.com/mcpmux/mcp-mux/commit/163ee0b0ef0ac0166be0ecf9e2f8bad1612dfad3))
* **gateway:** default FeatureSet for unmapped roots + Mapped workspaces filter ([#175](https://github.com/mcpmux/mcp-mux/issues/175)) ([7fc50a0](https://github.com/mcpmux/mcp-mux/commit/7fc50a00923f74f752e5c279f60e232c1865c3e5))
* pre-release update channel + automated pre-releases from main ([#159](https://github.com/mcpmux/mcp-mux/issues/159)) ([e9306c4](https://github.com/mcpmux/mcp-mux/commit/e9306c4a8ac1aee72be2530697a643b69fb130f6))
* **spaces:** per-space base directories scope workspace roots to a Space ([#179](https://github.com/mcpmux/mcp-mux/issues/179)) ([fb825cf](https://github.com/mcpmux/mcp-mux/commit/fb825cfe66c6f383ea1f52d290a5519a67bffd5f))
* workspace-root routing + Tool Optimization ([@mux](https://github.com/mux)) self-management + UI live-sync ([#151](https://github.com/mcpmux/mcp-mux/issues/151)) ([d614853](https://github.com/mcpmux/mcp-mux/commit/d6148538b6f40644f9367d3c872bc1f4f2f7be63))
* **workspaces:** bulk-clear unmapped folders + clearer approval opt-out ([#172](https://github.com/mcpmux/mcp-mux/issues/172)) ([09b561c](https://github.com/mcpmux/mcp-mux/commit/09b561c901170cac2c6546ef8680b313f292eee6))
* **workspaces:** setting to disable the new-folder mapping prompt ([#177](https://github.com/mcpmux/mcp-mux/issues/177)) ([d5df002](https://github.com/mcpmux/mcp-mux/commit/d5df002df03e9b80a0bd780ce9c52fd9e942d02e))


### Bug Fixes

* add Windsurf, JetBrains, and Android Studio to quick-connect grid ([#139](https://github.com/mcpmux/mcp-mux/issues/139)) ([fb58d9c](https://github.com/mcpmux/mcp-mux/commit/fb58d9ce6c46ec1a55356a9fecb35f34ae2b29f6))
* **deps:** resolve 4 transitive security advisories failing Dependabot ([#174](https://github.com/mcpmux/mcp-mux/issues/174)) ([eb32289](https://github.com/mcpmux/mcp-mux/commit/eb32289ca7f309c52223f17cf3a1e1c0f0a61d7c))
* **gateway:** ride out self-update port race + clearer update restart UX ([#173](https://github.com/mcpmux/mcp-mux/issues/173)) ([6868992](https://github.com/mcpmux/mcp-mux/commit/6868992faeb77c8fe32ad7c996b2d196ca586002))
* **oauth:** DCR skip-invalid redirect URIs + drop duplicate RFC 8707 resource param ([#158](https://github.com/mcpmux/mcp-mux/issues/158)) ([661f162](https://github.com/mcpmux/mcp-mux/commit/661f1620105803acfe07087e997a1d4d00aa77d5))
* **servers:** pin config-modal footer ([#163](https://github.com/mcpmux/mcp-mux/issues/163)) + silent Windows updates ([#165](https://github.com/mcpmux/mcp-mux/issues/165)) ([0ddbdb5](https://github.com/mcpmux/mcp-mux/commit/0ddbdb59c7229f8bd9dd0a4875216af5ab8977af))
* **spaces:** clearer base-directories UX ([#180](https://github.com/mcpmux/mcp-mux/issues/180)) ([4a69908](https://github.com/mcpmux/mcp-mux/commit/4a699085087b775439180ace2467cda708b26fc3))
* **storage:** purge orphaned feature_set_members after the refactor (migration 017) ([#167](https://github.com/mcpmux/mcp-mux/issues/167)) ([b90b05c](https://github.com/mcpmux/mcp-mux/commit/b90b05c038d9d1bc8fae395e83e0e8db713d3e3f))


### Documentation

* add Discord community link to README ([#149](https://github.com/mcpmux/mcp-mux/issues/149)) ([c32f78f](https://github.com/mcpmux/mcp-mux/commit/c32f78f7143177589ea96b4e33170f49cc343b30))
* add Workspaces and Tool Optimization guides ([#164](https://github.com/mcpmux/mcp-mux/issues/164)) ([25a6fbb](https://github.com/mcpmux/mcp-mux/commit/25a6fbb94d3efcbd0cd5a714ac452c5e61608250))
* complete the getting-started flow + workspace-driven routing ([#166](https://github.com/mcpmux/mcp-mux/issues/166)) ([92f8ac2](https://github.com/mcpmux/mcp-mux/commit/92f8ac2f053e27b4a1aec222eea7ff3f9986559c))

## [0.3.0](https://github.com/mcpmux/mcp-mux/compare/v0.2.3...v0.3.0) (2026-02-25)


### Features

* post-action UX guidance, ConfirmDialog, and client auto-select ([#136](https://github.com/mcpmux/mcp-mux/issues/136)) ([44d934c](https://github.com/mcpmux/mcp-mux/commit/44d934c678c4d7a2eebc996928e2fb37c07d7a8e))

## [0.2.3](https://github.com/mcpmux/mcp-mux/compare/v0.2.2...v0.2.3) (2026-02-21)


### Bug Fixes

* allow process restart after update and detect Homebrew version mismatch ([#134](https://github.com/mcpmux/mcp-mux/issues/134)) ([ecdbaca](https://github.com/mcpmux/mcp-mux/commit/ecdbacafaff573f497ce6db8614fa39993a28a32))
* debounce analytics search tracking to capture final query ([#132](https://github.com/mcpmux/mcp-mux/issues/132)) ([0f17ddb](https://github.com/mcpmux/mcp-mux/commit/0f17ddb768b5d309a3a73cc6df492f656e205f69))

## [0.2.2](https://github.com/mcpmux/mcp-mux/compare/v0.2.1...v0.2.2) (2026-02-20)


### Bug Fixes

* detect OAuth requirement from unexpected content-type responses ([#128](https://github.com/mcpmux/mcp-mux/issues/128)) ([d894d17](https://github.com/mcpmux/mcp-mux/commit/d894d17c7c4c5841b7eb39dc1d7068dbcb447656))
* wire up HTTP definition headers orthogonally from auth ([#125](https://github.com/mcpmux/mcp-mux/issues/125)) ([04380e0](https://github.com/mcpmux/mcp-mux/commit/04380e0979ab428351185d381001d209e6a4993b))


### Documentation

* add user guide with screenshots ([#130](https://github.com/mcpmux/mcp-mux/issues/130)) ([a97a133](https://github.com/mcpmux/mcp-mux/commit/a97a1333520fc1ac54f061344970cf493807ca87))
* add user guide with screenshots ([#131](https://github.com/mcpmux/mcp-mux/issues/131)) ([ee28e8b](https://github.com/mcpmux/mcp-mux/commit/ee28e8be432d2b1532f3f98067ba9004c4a18374))

## [0.2.1](https://github.com/mcpmux/mcp-mux/compare/v0.2.0...v0.2.1) (2026-02-19)


### Bug Fixes

* regenerate ICO with proper sizes & increase connection timeout ([#123](https://github.com/mcpmux/mcp-mux/issues/123)) ([2d88b25](https://github.com/mcpmux/mcp-mux/commit/2d88b259e9ca1bbc1ac57405854d732d8437cce3))


### Refactoring

* remove Password and Textarea from InputType enum ([#122](https://github.com/mcpmux/mcp-mux/issues/122)) ([bd06386](https://github.com/mcpmux/mcp-mux/commit/bd06386e04020da381135761a631ab38543ae414))

## [0.2.0](https://github.com/mcpmux/mcp-mux/compare/v0.1.2...v0.2.0) (2026-02-18)


### Features

* add select, file_path, and directory_path input types ([#121](https://github.com/mcpmux/mcp-mux/issues/121)) ([942ee1a](https://github.com/mcpmux/mcp-mux/commit/942ee1ae88f60aa1454bc97cec3839bcacf74454))


### Bug Fixes

* add one-click IDE install for VS Code and Cursor ([#119](https://github.com/mcpmux/mcp-mux/issues/119)) ([5b280fb](https://github.com/mcpmux/mcp-mux/commit/5b280fbfdcd04165827b7662ba6896cea96deb83))
* version display & update check ([#117](https://github.com/mcpmux/mcp-mux/issues/117)) ([b40c59b](https://github.com/mcpmux/mcp-mux/commit/b40c59bfb7b9ec19be8848abe04e38ba6fed1422))

## [0.1.2](https://github.com/mcpmux/mcp-mux/compare/v0.1.1...v0.1.2) (2026-02-18)


### Bug Fixes

* resolve npx/node PATH on macOS GUI apps ([#113](https://github.com/mcpmux/mcp-mux/issues/113)) ([98c013d](https://github.com/mcpmux/mcp-mux/commit/98c013d4e6955e678949df6068c038e1b8cf00fc))


### Documentation

* improve README first impression with problem/fix diagrams ([#109](https://github.com/mcpmux/mcp-mux/issues/109)) ([b15482b](https://github.com/mcpmux/mcp-mux/commit/b15482b32a016e3ca92753f26212f5827f744903))

## [0.1.1](https://github.com/mcpmux/mcp-mux/compare/v0.1.0...v0.1.1) (2026-02-16)


### Bug Fixes

* file-based keychain fallback for headless Linux/WSL ([#103](https://github.com/mcpmux/mcp-mux/issues/103)) ([9b60e0b](https://github.com/mcpmux/mcp-mux/commit/9b60e0bbe47a2318e7352efd3ba8b1888f393f38))
* stdio enable error UI state ([#104](https://github.com/mcpmux/mcp-mux/issues/104)) ([b4598e6](https://github.com/mcpmux/mcp-mux/commit/b4598e60e12d3389717fc2252bac8eb29e96f9c9))

## [0.1.0](https://github.com/mcpmux/mcp-mux/compare/v0.0.1...v0.1.0) (2026-02-16)

First public release of McpMux — the unified MCP gateway and manager for AI clients.

### Features

* Unified MCP gateway — configure servers once, connect every AI client through a single endpoint
* Encrypted credential storage via OS keychain (DPAPI, Keychain, Secret Service) with AES-256-GCM field-level encryption
* Spaces for organizing servers into workspaces with per-client access key authentication
* FeatureSet filtering — fine-grained control over tools, resources, and prompts per client
* OAuth 2.1 + PKCE with automatic token refresh for OAuth-enabled MCP servers
* Server discovery — browse and install from the community registry at mcpmux.com
* Streamable HTTP transport with SSE notifications
* Stdio transport with platform-specific process isolation
* Server connection logging with MCP protocol notifications and stderr capture
* Custom server configuration fields — environment variables, arguments, and headers
* Default values for server input definitions
* McpMux-branded OAuth authorization pages
* System tray with autostart on login
* Built-in auto-updater with signed releases
* Cross-platform installers — Windows (NSIS), macOS (DMG via Homebrew), Linux (APT + AppImage + .deb)
