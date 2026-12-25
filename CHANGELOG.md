# Changelog

## [0.6.0](https://github.com/wayhouse-proxy/wayhouse/compare/v0.5.0...v0.6.0) (2026-12-25)


### Features

* **controller:** replicated console session store API ([#924](https://github.com/wayhouse-proxy/wayhouse/issues/924)) ([#930](https://github.com/wayhouse-proxy/wayhouse/issues/930)) ([67b07c8](https://github.com/wayhouse-proxy/wayhouse/commit/67b07c87195e894c4c53720809b2114a6a26815a))
* **core:** follow token files while running, first in the aggregator ([#950](https://github.com/wayhouse-proxy/wayhouse/issues/950)) ([addb36a](https://github.com/wayhouse-proxy/wayhouse/commit/addb36a12daf386c3a1dbc0f8075b51cc480ac0b))
* **core:** the controller follows its token files and Vault references ([#954](https://github.com/wayhouse-proxy/wayhouse/issues/954)) ([7332bf0](https://github.com/wayhouse-proxy/wayhouse/commit/7332bf09f320034224d5cadc665d18cb2f9c4f0e))
* **core:** the proxy, agent and certsync follow their token files ([#955](https://github.com/wayhouse-proxy/wayhouse/issues/955)) ([71f0725](https://github.com/wayhouse-proxy/wayhouse/commit/71f0725b0ee26aa007d3347529c6414bc63ce64b))
* **core:** vault:// token references, read by the aggregator first ([#951](https://github.com/wayhouse-proxy/wayhouse/issues/951)) ([13d8f66](https://github.com/wayhouse-proxy/wayhouse/commit/13d8f66d39f517836e3bd6e7577b9d630bd4d3a1))
* **plugins:** fleet_nodes capability and fleet_nodes_get (ABI 0.4) ([#935](https://github.com/wayhouse-proxy/wayhouse/issues/935)) ([d701776](https://github.com/wayhouse-proxy/wayhouse/commit/d701776024196b0a12112c2a33fe323c95101c24))
* **plugins:** proxy node report, --public-addr and the leader node board ([#926](https://github.com/wayhouse-proxy/wayhouse/issues/926)) ([15bb59f](https://github.com/wayhouse-proxy/wayhouse/commit/15bb59f80558fa46c29c16c105c2fee0dd92b101))
* **ui:** an admin can end every session of one person ([#968](https://github.com/wayhouse-proxy/wayhouse/issues/968)) ([1a517a7](https://github.com/wayhouse-proxy/wayhouse/commit/1a517a743711496850f228b105471dd0a0332dab))
* **ui:** OIDC single sign-on login, single issuer ([#922](https://github.com/wayhouse-proxy/wayhouse/issues/922)) ([#927](https://github.com/wayhouse-proxy/wayhouse/issues/927)) ([c3b1d90](https://github.com/wayhouse-proxy/wayhouse/commit/c3b1d9078a06a7d5e490b34a241b3c392d688f06))
* **ui:** optional SSO allow-file ([#910](https://github.com/wayhouse-proxy/wayhouse/issues/910)) ([#936](https://github.com/wayhouse-proxy/wayhouse/issues/936)) ([578bfdb](https://github.com/wayhouse-proxy/wayhouse/commit/578bfdb14881d31c21491bec05ae9704b0a30b5f))
* **ui:** several SSO providers with mix-up defences ([#923](https://github.com/wayhouse-proxy/wayhouse/issues/923)) ([#939](https://github.com/wayhouse-proxy/wayhouse/issues/939)) ([e86a210](https://github.com/wayhouse-proxy/wayhouse/commit/e86a210c70e41569a4d7df60e61b7fece9a59d76))
* **ui:** shared SSO session store in the controller ([#925](https://github.com/wayhouse-proxy/wayhouse/issues/925)) ([#937](https://github.com/wayhouse-proxy/wayhouse/issues/937)) ([92ca409](https://github.com/wayhouse-proxy/wayhouse/commit/92ca409ca8170c62956366c5b7b2bbfb5ccd6fbd))
* **ui:** sign out at the SSO provider ([#923](https://github.com/wayhouse-proxy/wayhouse/issues/923)) ([#941](https://github.com/wayhouse-proxy/wayhouse/issues/941)) ([78c2fdf](https://github.com/wayhouse-proxy/wayhouse/commit/78c2fdf81054d4c9771a4b0d5df34f1d799a3210))
* **ui:** SSO UserInfo fallback for missing claims ([#923](https://github.com/wayhouse-proxy/wayhouse/issues/923)) ([#938](https://github.com/wayhouse-proxy/wayhouse/issues/938)) ([3742ebd](https://github.com/wayhouse-proxy/wayhouse/commit/3742ebd21da4536420a5c9d832174a05a840240d))
* **ui:** UI, web-sync and wayhouse-control follow rotated tokens ([#956](https://github.com/wayhouse-proxy/wayhouse/issues/956)) ([0218285](https://github.com/wayhouse-proxy/wayhouse/commit/0218285ce24e523f1e210e62197073a3ba566277))


### Bug Fixes

* **core:** a new UDP listener takes its port from whichever listener had it ([#995](https://github.com/wayhouse-proxy/wayhouse/issues/995)) ([cb20ce8](https://github.com/wayhouse-proxy/wayhouse/commit/cb20ce8f985f2762a7023815e7ccc88c755db4e0))
* **core:** gossip the health verdict, not a single probe ([#997](https://github.com/wayhouse-proxy/wayhouse/issues/997)) ([d1cce68](https://github.com/wayhouse-proxy/wayhouse/commit/d1cce68374880f8557b8cd29938027ecc8885675))
* **core:** never send a loopback request through the environment's proxy ([#953](https://github.com/wayhouse-proxy/wayhouse/issues/953)) ([7832429](https://github.com/wayhouse-proxy/wayhouse/commit/78324297c66f8d8a11b4de1239e9fada67b7b599))
* **deploy:** build the web proxy image with Caddy 2.11.9 and patched libraries ([#985](https://github.com/wayhouse-proxy/wayhouse/issues/985)) ([3bce8ae](https://github.com/wayhouse-proxy/wayhouse/commit/3bce8ae40ddd3c4900e0cf07223df76e00e045de))
* **deps:** update wasmtime and crates with RustSec fixes ([#934](https://github.com/wayhouse-proxy/wayhouse/issues/934)) ([2a63841](https://github.com/wayhouse-proxy/wayhouse/commit/2a63841e6ff89738810ce84c1902d6e7dd7aa1d9))
* **ha:** keep replicas in step after a replayed revert, and purge the log atomically ([#990](https://github.com/wayhouse-proxy/wayhouse/issues/990)) ([68e0cda](https://github.com/wayhouse-proxy/wayhouse/commit/68e0cda2d97894ecf07e95ab7b6ad696e0ed71cc))
* **http:** end a request to a peer that went silent ([#998](https://github.com/wayhouse-proxy/wayhouse/issues/998)) ([aefc49e](https://github.com/wayhouse-proxy/wayhouse/commit/aefc49ef98f2263554d4b60ae3ea925c2a375445))
* **plugin-host:** drop backend_health with an option-bound backends section ([#942](https://github.com/wayhouse-proxy/wayhouse/issues/942)) ([ec7de51](https://github.com/wayhouse-proxy/wayhouse/commit/ec7de51fbc5c63840cb4a949692349b8861a7fb3))
* **plugin-host:** option-bound fleet_nodes networks, plus a fleet test ([#940](https://github.com/wayhouse-proxy/wayhouse/issues/940)) ([1a96007](https://github.com/wayhouse-proxy/wayhouse/commit/1a96007c535d9a2c4e1cdc5e586362704f61983c))
* **plugin:** run init in every instance before an entry point ([#987](https://github.com/wayhouse-proxy/wayhouse/issues/987)) ([5977d67](https://github.com/wayhouse-proxy/wayhouse/commit/5977d6729a759adbe25c741c8e363de22552aefc))
* **proxy:** never put an older controller revision back ([#999](https://github.com/wayhouse-proxy/wayhouse/issues/999)) ([8b7fc1d](https://github.com/wayhouse-proxy/wayhouse/commit/8b7fc1df51b5d1e6ba7db6643b6ba51a391070c7))
* **proxy:** report again soon after the controller takes no health reports ([#972](https://github.com/wayhouse-proxy/wayhouse/issues/972)) ([189ed2a](https://github.com/wayhouse-proxy/wayhouse/commit/189ed2a73667b6e7b8e020a8a29c2b62a11bef0b))
* **proxy:** start the first backend source a reload adds, and stop replaced ones cleanly ([#996](https://github.com/wayhouse-proxy/wayhouse/issues/996)) ([79480e6](https://github.com/wayhouse-proxy/wayhouse/commit/79480e6cd58670c755b8681e92e24964bc484022))
* **ui:** ask for a username when the console uses a users file ([#992](https://github.com/wayhouse-proxy/wayhouse/issues/992)) ([3d9f11c](https://github.com/wayhouse-proxy/wayhouse/commit/3d9f11c07418de5add6c5979a80c4451a25579de))
* **ui:** keep canaries, YAML anchors and new node credentials safe ([#994](https://github.com/wayhouse-proxy/wayhouse/issues/994)) ([993be6a](https://github.com/wayhouse-proxy/wayhouse/commit/993be6ae6755d4dbaf6011e49175405046269dea))
* **ui:** retry the SSO provider every 10 s after a day of outage ([#912](https://github.com/wayhouse-proxy/wayhouse/issues/912)) ([#945](https://github.com/wayhouse-proxy/wayhouse/issues/945)) ([56b9ddb](https://github.com/wayhouse-proxy/wayhouse/commit/56b9ddbcd14db829be9fe011b7004d8e4c210435))
* **ui:** SSO login pause and Secure cookie; warn about an unnamed proxy ([#969](https://github.com/wayhouse-proxy/wayhouse/issues/969)) ([c7fd0b0](https://github.com/wayhouse-proxy/wayhouse/commit/c7fd0b071afde65d0d955e06b2e929c2eba7fbe9))
* **ui:** update vite to 6.4.6 (critical alert [#24](https://github.com/wayhouse-proxy/wayhouse/issues/24)) ([#933](https://github.com/wayhouse-proxy/wayhouse/issues/933)) ([7c80a5b](https://github.com/wayhouse-proxy/wayhouse/commit/7c80a5b56d07667cc968e8980f0e5c8b3c10be9d))

## [0.5.0](https://github.com/wayhouse-proxy/wayhouse/compare/v0.4.0...v0.5.0) (2026-12-04)


### ⚠ BREAKING CHANGES

* **security:** private CA and certificates on ML-DSA-65 ([#868](https://github.com/wayhouse-proxy/wayhouse/issues/868))
* TLS 1.3 only, plain-http HA links need --allow-insecure-ha ([#860](https://github.com/wayhouse-proxy/wayhouse/issues/860))
* **tunnel:** require a preshared key for every origin ([#862](https://github.com/wayhouse-proxy/wayhouse/issues/862))

### Features

* describe the proxy admin API with OpenAPI generated from the handlers ([#845](https://github.com/wayhouse-proxy/wayhouse/issues/845)) ([6b59660](https://github.com/wayhouse-proxy/wayhouse/commit/6b59660b865ed0cbee7677ea94d84575356241b4))
* **security:** add a backup public-key slot for the registry and release feed keys ([#879](https://github.com/wayhouse-proxy/wayhouse/issues/879)) ([f06bd65](https://github.com/wayhouse-proxy/wayhouse/commit/f06bd657ea1b7ea80499a89aea8151c55d091d52))
* **security:** pin the backup public keys for the registry and release feed ([#880](https://github.com/wayhouse-proxy/wayhouse/issues/880)) ([49f509b](https://github.com/wayhouse-proxy/wayhouse/commit/49f509b67002b669e1845179a71ba7666d1fe24f))
* **security:** pin the ML-DSA-65 registry and release feed public keys ([#864](https://github.com/wayhouse-proxy/wayhouse/issues/864)) ([410b1dd](https://github.com/wayhouse-proxy/wayhouse/commit/410b1ddbcdf91c76ca8db6b29f49879916788db1))
* **security:** private CA and certificates on ML-DSA-65 ([#868](https://github.com/wayhouse-proxy/wayhouse/issues/868)) ([8f713fa](https://github.com/wayhouse-proxy/wayhouse/commit/8f713fa4dff2ef69e89e5abb58888d4ce86abe1c))
* **security:** sign registry artifacts and the release feed with ML-DSA-65 ([#861](https://github.com/wayhouse-proxy/wayhouse/issues/861)) ([8c3cfe7](https://github.com/wayhouse-proxy/wayhouse/commit/8c3cfe76914c029a73cdf5c80e23e4438777e6ed))
* **security:** step-up assertion on ML-DSA-65 instead of Ed25519 ([#863](https://github.com/wayhouse-proxy/wayhouse/issues/863)) ([aeecfc9](https://github.com/wayhouse-proxy/wayhouse/commit/aeecfc902e22c33c151541519a339252cbcf2b3f))
* TLS 1.3 only, plain-http HA links need --allow-insecure-ha ([#860](https://github.com/wayhouse-proxy/wayhouse/issues/860)) ([f7fc857](https://github.com/wayhouse-proxy/wayhouse/commit/f7fc85726d80deaccc74c4b5197ff8008a3f507d))
* **tunnel:** require a preshared key for every origin ([#862](https://github.com/wayhouse-proxy/wayhouse/issues/862)) ([217bb71](https://github.com/wayhouse-proxy/wayhouse/commit/217bb7119cf1ecaf5f8a89602c419c71086d1a42))


### Bug Fixes

* **controller:** flag keyless origins and tidy tunnel key leftovers ([#878](https://github.com/wayhouse-proxy/wayhouse/issues/878)) ([6e7b1e6](https://github.com/wayhouse-proxy/wayhouse/commit/6e7b1e6dc29bb5b00ae62b88756c022d426a19fc))
* regenerate proxy-admin.json in make update-openapi ([#892](https://github.com/wayhouse-proxy/wayhouse/issues/892)) ([dcf2df0](https://github.com/wayhouse-proxy/wayhouse/commit/dcf2df04a73021b730e7803ff89a627738a623a4))
* **security:** bump react-router to 7.18.7 ([#891](https://github.com/wayhouse-proxy/wayhouse/issues/891)) ([8c7f2a4](https://github.com/wayhouse-proxy/wayhouse/commit/8c7f2a48a5dab0cf5edb621635aa0d6c00d748d0))

## [0.4.0](https://github.com/wayhouse-proxy/wayhouse/compare/v0.3.0...v0.4.0) (2026-11-25)


### ⚠ BREAKING CHANGES

* **security:** tokens from files, not argv ([#628](https://github.com/wayhouse-proxy/wayhouse/issues/628))
* **plugins:** plugin ABI 0.2 with manifest options and capability bindings ([#486](https://github.com/wayhouse-proxy/wayhouse/issues/486))

### Features

* **aggregator:** AG1 fleet feature rollup, config revision, node list and stats fixes ([#554](https://github.com/wayhouse-proxy/wayhouse/issues/554)) ([3cc0a8f](https://github.com/wayhouse-proxy/wayhouse/commit/3cc0a8f6fae32a97d6a147fb54304f891e598caa))
* **aggregator:** paged, filtered node list with region and tags ([#502](https://github.com/wayhouse-proxy/wayhouse/issues/502)) ([ef00c32](https://github.com/wayhouse-proxy/wayhouse/commit/ef00c324a723c5df34738e777529e60e3ebef79f))
* **aggregator:** rolling fleet stats and GET /fleet/stats ([#492](https://github.com/wayhouse-proxy/wayhouse/issues/492)) ([11fdf87](https://github.com/wayhouse-proxy/wayhouse/commit/11fdf875862284093deaf0904e107e4baea01049))
* **config:** admin token and gossip PSK accept { secret: name } (K1b) ([#573](https://github.com/wayhouse-proxy/wayhouse/issues/573)) ([ac81df0](https://github.com/wayhouse-proxy/wayhouse/commit/ac81df0404db6582e61c07930be8d46dabd73bf8))
* **config:** feature-flag registry, features: section and GET /features ([#512](https://github.com/wayhouse-proxy/wayhouse/issues/512)) ([ed95b9b](https://github.com/wayhouse-proxy/wayhouse/commit/ed95b9bf48632fe52cfdd1352100097b1f2fc30c))
* **config:** per-item enabled: to park listeners, sources, resolvers, sites and filters (F2) ([#559](https://github.com/wayhouse-proxy/wayhouse/issues/559)) ([d21fef1](https://github.com/wayhouse-proxy/wayhouse/commit/d21fef139e391f31f9cace7ee7bdc08e6335bc52))
* **control:** compose overlay, image and smoke test for wayhouse-control ([#667](https://github.com/wayhouse-proxy/wayhouse/issues/667)) ([ea10e97](https://github.com/wayhouse-proxy/wayhouse/commit/ea10e97cc23df104e5a3615513c1aab0678ff4cb))
* **control:** init --control and systemd unit for wayhouse-control ([#664](https://github.com/wayhouse-proxy/wayhouse/issues/664)) ([fc92492](https://github.com/wayhouse-proxy/wayhouse/commit/fc92492004f9f9316654cf5cfaeb30c020906c32))
* **controller:** --ui-token scoped token for the operator console ([#638](https://github.com/wayhouse-proxy/wayhouse/issues/638)) ([#713](https://github.com/wayhouse-proxy/wayhouse/issues/713)) ([c0f0f0f](https://github.com/wayhouse-proxy/wayhouse/commit/c0f0f0fe7f5d835c205ab511d70481de2dc47843))
* **controller:** add a cert command to issue and renew leaf certificates ([#772](https://github.com/wayhouse-proxy/wayhouse/issues/772)) ([e6c2609](https://github.com/wayhouse-proxy/wayhouse/commit/e6c2609494710fee7692da6e79541b40c46f98b2))
* **controller:** check the shape of a saved filter ([#787](https://github.com/wayhouse-proxy/wayhouse/issues/787)) ([6639c49](https://github.com/wayhouse-proxy/wayhouse/commit/6639c49e0dd32718c53991cf2ff6f2774eb1bf34))
* **controller:** cluster secret store and proxy unseal (K1c) ([#574](https://github.com/wayhouse-proxy/wayhouse/issues/574)) ([5acf160](https://github.com/wayhouse-proxy/wayhouse/commit/5acf160e4ba3fef41939d103b5188b8c6aa5c31c))
* **controller:** config validate endpoint, base-revision guard and schema endpoint ([#485](https://github.com/wayhouse-proxy/wayhouse/issues/485)) ([469ad0d](https://github.com/wayhouse-proxy/wayhouse/commit/469ad0d8116e370d949b324a124e0a7217303bf2))
* **controller:** confirm-and-revert for risky config revisions ([#500](https://github.com/wayhouse-proxy/wayhouse/issues/500)) ([4d17d58](https://github.com/wayhouse-proxy/wayhouse/commit/4d17d585bd3c6edd285c24b9278510b135040896))
* **controller:** emergency feature-flag overrides ([#517](https://github.com/wayhouse-proxy/wayhouse/issues/517)) ([85bf370](https://github.com/wayhouse-proxy/wayhouse/commit/85bf370d7cce5319714b91e08b86a38e33c147b6))
* **controller:** reconcile plugin installs from a plugins file (P6) ([#571](https://github.com/wayhouse-proxy/wayhouse/issues/571)) ([067ef7a](https://github.com/wayhouse-proxy/wayhouse/commit/067ef7ada18284c18113f600312059d4ab5f7363))
* **controller:** redact secrets in retired config revisions ([#763](https://github.com/wayhouse-proxy/wayhouse/issues/763)) ([4e6092e](https://github.com/wayhouse-proxy/wayhouse/commit/4e6092ee2bc466073cf4f9fe09218b9940294865))
* **controller:** scrub retired plaintext secrets from the raft log and snapshots ([#764](https://github.com/wayhouse-proxy/wayhouse/issues/764)) ([3df4237](https://github.com/wayhouse-proxy/wayhouse/commit/3df4237d915bd73d68593449499b6d83be78f9d9))
* **controller:** separate proxy and agent tokens from the admin token ([#617](https://github.com/wayhouse-proxy/wayhouse/issues/617)) ([25b9153](https://github.com/wayhouse-proxy/wayhouse/commit/25b91533de9297f283c066da971811def931530e))
* **controller:** stored UI data (dashboards, themes, filters, layout, defaults) ([#497](https://github.com/wayhouse-proxy/wayhouse/issues/497)) ([2e42b4d](https://github.com/wayhouse-proxy/wayhouse/commit/2e42b4d36a4a14d88ac783432e74a9dd76f59ff9))
* **controller:** suspend and resume plugin capabilities (F5) ([#566](https://github.com/wayhouse-proxy/wayhouse/issues/566)) ([b26a6d6](https://github.com/wayhouse-proxy/wayhouse/commit/b26a6d6dd2d65aec95c715dcdcae7a69bc89cd95))
* **controller:** theme contrast checks on save ([#508](https://github.com/wayhouse-proxy/wayhouse/issues/508)) ([d7e4225](https://github.com/wayhouse-proxy/wayhouse/commit/d7e42259eb0421dc3863bd6482cc295bdfd39036))
* **controller:** wire the control-plane feature flags (F3b) ([#565](https://github.com/wayhouse-proxy/wayhouse/issues/565)) ([e228d15](https://github.com/wayhouse-proxy/wayhouse/commit/e228d154c188830df07c9c07b0765bbf5e6d7731))
* **control:** wayhouse-control, controller + aggregator + UI in one process ([#663](https://github.com/wayhouse-proxy/wayhouse/issues/663)) ([c9e3100](https://github.com/wayhouse-proxy/wayhouse/commit/c9e31007396f8092ad09fcc65bbf778f5d09364e))
* **core:** warn when every listener is parked ([#753](https://github.com/wayhouse-proxy/wayhouse/issues/753)) ([72678dd](https://github.com/wayhouse-proxy/wayhouse/commit/72678dd3f12a88a5e5efe8e7f7bb829aa7dd5460))
* **deploy:** give the UI its own controller token in every bundle ([#638](https://github.com/wayhouse-proxy/wayhouse/issues/638)) ([#714](https://github.com/wayhouse-proxy/wayhouse/issues/714)) ([df967fe](https://github.com/wayhouse-proxy/wayhouse/commit/df967fe54152bf478cf2e82e72fdef1d39254685))
* **deploy:** Grafana dashboard and Prometheus alert rules ([#451](https://github.com/wayhouse-proxy/wayhouse/issues/451)) ([aa0b9ef](https://github.com/wayhouse-proxy/wayhouse/commit/aa0b9ef4b024ff8f7a773f6807859ab982433f75))
* **deploy:** Kustomize overlays for Kubernetes (single, ha, web-gateway) ([#453](https://github.com/wayhouse-proxy/wayhouse/issues/453)) ([94dd5dc](https://github.com/wayhouse-proxy/wayhouse/commit/94dd5dc076f0fc4535e4c7d7d060385108300599))
* **deploy:** solo bundle for a single box (S1) ([#578](https://github.com/wayhouse-proxy/wayhouse/issues/578)) ([8700f41](https://github.com/wayhouse-proxy/wayhouse/commit/8700f41b9f87859760577d8ddc422dca11fcea9a))
* **deploy:** systemd units for Caddy, web-sync and certsync ([#798](https://github.com/wayhouse-proxy/wayhouse/issues/798)) ([37b8a7b](https://github.com/wayhouse-proxy/wayhouse/commit/37b8a7b0a6d01424451bf2c28ffb1553212b31fb))
* **enroll:** --ha-node-id-file for an enrolled controller replica ([#660](https://github.com/wayhouse-proxy/wayhouse/issues/660)) ([b214aa7](https://github.com/wayhouse-proxy/wayhouse/commit/b214aa7531135a791733667da5c8376e6a0d375f))
* **enroll:** pool controller codes that allocate Raft node ids ([#659](https://github.com/wayhouse-proxy/wayhouse/issues/659)) ([8b0efcf](https://github.com/wayhouse-proxy/wayhouse/commit/8b0efcf9fac9318809e643f09fb32241891e0ffd))
* **enroll:** signed step-up assertion replaces the shared step-up secret ([#715](https://github.com/wayhouse-proxy/wayhouse/issues/715)) ([36e575f](https://github.com/wayhouse-proxy/wayhouse/commit/36e575f5442793de7c3c257db44ae2fc9c9ea41c))
* **fleet:** operator-edited node tags (PUT/DELETE /api/fleet/nodes/{id}/tags) ([#524](https://github.com/wayhouse-proxy/wayhouse/issues/524)) ([12f5367](https://github.com/wayhouse-proxy/wayhouse/commit/12f53670dd7dcd15101d743b48f7ec088fbac371))
* **ha:** join a controller replica by one-time code ([#643](https://github.com/wayhouse-proxy/wayhouse/issues/643)) ([f283434](https://github.com/wayhouse-proxy/wayhouse/commit/f283434e7e80a610efb6fb99a522082b93cfdd06))
* **http:** header-read timeout and connection cap for the fleet HTTP servers ([#738](https://github.com/wayhouse-proxy/wayhouse/issues/738)) ([ba65eec](https://github.com/wayhouse-proxy/wayhouse/commit/ba65eecb029770a87bf79672ed532940edb56fce))
* **k8s:** ha-enrolled overlay, controller replicas join with one pool code ([#661](https://github.com/wayhouse-proxy/wayhouse/issues/661)) ([e01eceb](https://github.com/wayhouse-proxy/wayhouse/commit/e01ecebbd8241daeea722a5ccc72767b58b03c76))
* **k8s:** per-node enrollment with one multi-use code ([#657](https://github.com/wayhouse-proxy/wayhouse/issues/657)) ([5494a5e](https://github.com/wayhouse-proxy/wayhouse/commit/5494a5e014aefbcb876c3f71e38b33908620d812))
* **plugin-host:** ABI 0.3 with the backends capability and web route kind ([#724](https://github.com/wayhouse-proxy/wayhouse/issues/724)) ([0077dc0](https://github.com/wayhouse-proxy/wayhouse/commit/0077dc09cf67ff0e4542b341f3da0ef92d70a815))
* **plugins:** backend-health feed, route expiry and web routes in the overlay ([#728](https://github.com/wayhouse-proxy/wayhouse/issues/728)) ([3bf3093](https://github.com/wayhouse-proxy/wayhouse/commit/3bf309383de17c5f986a1955e552e3eda5de27f5))
* **plugins:** config edit API and UI proxies for secrets, webhook, status ([#506](https://github.com/wayhouse-proxy/wayhouse/issues/506)) ([248b5b9](https://github.com/wayhouse-proxy/wayhouse/commit/248b5b9278c500aa6ed15da304099b04a92f61fb))
* **plugins:** plugin ABI 0.2 with manifest options and capability bindings ([#486](https://github.com/wayhouse-proxy/wayhouse/issues/486)) ([10201de](https://github.com/wayhouse-proxy/wayhouse/commit/10201de6bdf0ae7a8ada5a1ca9e7a416fbc9766f))
* **plugins:** set the webhook rate limits with controller flags ([#754](https://github.com/wayhouse-proxy/wayhouse/issues/754)) ([971786b](https://github.com/wayhouse-proxy/wayhouse/commit/971786b92c6328b1f39f4a8b3e452f2b8638afc0))
* **proxy:** --plugin-overlay-file for plugin routes without a controller ([#732](https://github.com/wayhouse-proxy/wayhouse/issues/732)) ([55ce1c1](https://github.com/wayhouse-proxy/wayhouse/commit/55ce1c1f2f7419c4d440284356d7f0d6a77d1f69))
* **proxy:** edit a file-config proxy's config from the UI (GET/PUT /config/file, --proxy-url) ([#734](https://github.com/wayhouse-proxy/wayhouse/issues/734)) ([19bc2bb](https://github.com/wayhouse-proxy/wayhouse/commit/19bc2bbe6dafdc97fdde4b7ae40a1320a46b80a6))
* **proxy:** sealed secret store for file-config proxies (S2a) ([#579](https://github.com/wayhouse-proxy/wayhouse/issues/579)) ([26ca825](https://github.com/wayhouse-proxy/wayhouse/commit/26ca825fd9503b7e143ee32d026d232d79bb7cf3))
* **proxy:** wire the data-plane feature flags (F3a) ([#562](https://github.com/wayhouse-proxy/wayhouse/issues/562)) ([87cebb5](https://github.com/wayhouse-proxy/wayhouse/commit/87cebb558364930ec3104261554a6fcbc0e3de57))
* **registry:** index schema 2 with a catalog, detail files, categories and tags ([#651](https://github.com/wayhouse-proxy/wayhouse/issues/651)) ([44a0a24](https://github.com/wayhouse-proxy/wayhouse/commit/44a0a247797549097f482368ca642107db5763ea))
* **registry:** signatures must name the artifact they sign ([#612](https://github.com/wayhouse-proxy/wayhouse/issues/612)) ([5f84f28](https://github.com/wayhouse-proxy/wayhouse/commit/5f84f28759390d21d3b9d671f51b26c94c95284f))
* **registry:** signed release feed and the workflow job that publishes it ([#723](https://github.com/wayhouse-proxy/wayhouse/issues/723)) ([5a372c3](https://github.com/wayhouse-proxy/wayhouse/commit/5a372c38564dc49a9e5304d44f35970400b2367b))
* **registry:** upgrade a schema 1 previous index in wayhouse-registry-gen ([#655](https://github.com/wayhouse-proxy/wayhouse/issues/655)) ([952bc6e](https://github.com/wayhouse-proxy/wayhouse/commit/952bc6e555c12644aafbf2c2d2f242a2c8931cb1))
* **registry:** verify-plugin in wayhouse-registry-gen runs the client's plugin-index validator ([#698](https://github.com/wayhouse-proxy/wayhouse/issues/698)) ([066879b](https://github.com/wayhouse-proxy/wayhouse/commit/066879b1f89dbc149b20bab63e65f7308365d0b3))
* **secrets:** apply a rotated admin token and gossip key on reload ([#758](https://github.com/wayhouse-proxy/wayhouse/issues/758)) ([48e325a](https://github.com/wayhouse-proxy/wayhouse/commit/48e325a6f737da9d1ecfbbf328b97426d044695d))
* **secrets:** bind a revision into sealed cluster secrets and refuse rollbacks ([#777](https://github.com/wayhouse-proxy/wayhouse/issues/777)) ([31d6f26](https://github.com/wayhouse-proxy/wayhouse/commit/31d6f263495521c99e47746bd657f63523013f80))
* **security:** enroll proxies, aggregators and UIs by one-time code ([#636](https://github.com/wayhouse-proxy/wayhouse/issues/636)) ([ef8a794](https://github.com/wayhouse-proxy/wayhouse/commit/ef8a794d2b74593a02f91dbadd3276167161d3f9))
* **security:** hybrid post-quantum TLS key exchange (X25519MLKEM768) ([#632](https://github.com/wayhouse-proxy/wayhouse/issues/632)) ([c3324fe](https://github.com/wayhouse-proxy/wayhouse/commit/c3324fe85bf4fca5daa285850013cd4a48487d14))
* **security:** Kubernetes manifests on https with the init TLS Secret ([#640](https://github.com/wayhouse-proxy/wayhouse/issues/640)) ([0782538](https://github.com/wayhouse-proxy/wayhouse/commit/0782538dde79ea443330330302f9b606f27d127d))
* **security:** one-time-code enrollment for origin agents with per-origin tunnel PSK ([#633](https://github.com/wayhouse-proxy/wayhouse/issues/633)) ([2bdfd31](https://github.com/wayhouse-proxy/wayhouse/commit/2bdfd31f60b383443e83d752cb594712ae18e92c))
* **security:** rotate an origin's tunnel PSK and issue per-origin tokens ([#650](https://github.com/wayhouse-proxy/wayhouse/issues/650)) ([0ff5e5d](https://github.com/wayhouse-proxy/wayhouse/commit/0ff5e5d519a94b182bbb438b3484da7b10f6ca90))
* **security:** tokens from files, not argv ([#628](https://github.com/wayhouse-proxy/wayhouse/issues/628)) ([435eb26](https://github.com/wayhouse-proxy/wayhouse/commit/435eb26e04bb4603f45e06dbc632a5642bb1bcfc))
* **security:** wayhouse-controller init with TLS certificates; solo bundles on https ([#635](https://github.com/wayhouse-proxy/wayhouse/issues/635)) ([70e0b34](https://github.com/wayhouse-proxy/wayhouse/commit/70e0b344b0e9dc635bd26349109411989152ba7d))
* **settings:** give each program its own settings directory ([#773](https://github.com/wayhouse-proxy/wayhouse/issues/773)) ([3a9020c](https://github.com/wayhouse-proxy/wayhouse/commit/3a9020cfa7d593a083d663a00b2b147820bdc698))
* **settings:** process flags from a settings file with trial applies (G1a) ([#586](https://github.com/wayhouse-proxy/wayhouse/issues/586)) ([1f43843](https://github.com/wayhouse-proxy/wayhouse/commit/1f438437d02c96caecc0c838d94315e3960fffc0))
* **ui:** --trusted-proxy for a per-client login delay behind a proxy ([#704](https://github.com/wayhouse-proxy/wayhouse/issues/704)) ([bd5a67b](https://github.com/wayhouse-proxy/wayhouse/commit/bd5a67b81c729438733cc2e9a2d6f08c3833e969))
* **ui:** accept CIDR blocks for --trusted-proxy ([#771](https://github.com/wayhouse-proxy/wayhouse/issues/771)) ([bbdf1e7](https://github.com/wayhouse-proxy/wayhouse/commit/bbdf1e749e302a029901a1ff17bbee112ffe9b67))
* **ui:** Add node mints a pool controller code for Kubernetes ([#666](https://github.com/wayhouse-proxy/wayhouse/issues/666)) ([e28fc3f](https://github.com/wayhouse-proxy/wayhouse/commit/e28fc3f720149525295159f169d24eb5fc884363))
* **ui:** Add node page generates the one-command setup for every role ([#645](https://github.com/wayhouse-proxy/wayhouse/issues/645)) ([a5b2901](https://github.com/wayhouse-proxy/wayhouse/commit/a5b2901bb24a6c8998fafcd5bea84c84b3563cfa))
* **ui:** config editing with confirm-and-revert, canary and source editor (A3b) ([#526](https://github.com/wayhouse-proxy/wayhouse/issues/526)) ([5d4ff63](https://github.com/wayhouse-proxy/wayhouse/commit/5d4ff639e2146ca5afbb2e80d1330c9fb52b7739))
* **ui:** config rollout spread, dashboard revisions, atomic rename, default dashboard ([#725](https://github.com/wayhouse-proxy/wayhouse/issues/725)) ([dd33ca8](https://github.com/wayhouse-proxy/wayhouse/commit/dd33ca8442a7e16afc4a691a0dab5c44248c1760))
* **ui:** controller replica role in Add node ([#656](https://github.com/wayhouse-proxy/wayhouse/issues/656)) ([5c9991f](https://github.com/wayhouse-proxy/wayhouse/commit/5c9991f5ae1c407bc0969a1ef50dd0ff0aac54e3))
* **ui:** daily release check with a header note and About entry ([#730](https://github.com/wayhouse-proxy/wayhouse/issues/730)) ([595404c](https://github.com/wayhouse-proxy/wayhouse/commit/595404c29e8ba6f89aa6ac531eb18e8a65feed84))
* **ui:** dashboard page and widget system (W1) ([#514](https://github.com/wayhouse-proxy/wayhouse/issues/514)) ([1921af3](https://github.com/wayhouse-proxy/wayhouse/commit/1921af3b2fa85f720ade02f57eefff17091dcdfe))
* **ui:** design-system foundation (U1a) ([#490](https://github.com/wayhouse-proxy/wayhouse/issues/490)) ([37d375e](https://github.com/wayhouse-proxy/wayhouse/commit/37d375e5e25fcb943f66ba778c2ffca6fd44bb42))
* **ui:** edit a node's operator tags in the fleet inspector ([#531](https://github.com/wayhouse-proxy/wayhouse/issues/531)) ([d82546e](https://github.com/wayhouse-proxy/wayhouse/commit/d82546e1fb44e3b100994cef6a5d666015e00d4a))
* **ui:** edit process flags from the UI with trial applies (G1b) ([#587](https://github.com/wayhouse-proxy/wayhouse/issues/587)) ([d81b4af](https://github.com/wayhouse-proxy/wayhouse/commit/d81b4af2b2b49b5554fef8a99b9c5c5e17b59eaf))
* **ui:** features page with source badges and emergency overrides (F6) ([#540](https://github.com/wayhouse-proxy/wayhouse/issues/540)) ([3a7d7be](https://github.com/wayhouse-proxy/wayhouse/commit/3a7d7bed4695d0678c3fa6a14b0ac5f07777eb6f))
* **ui:** fetch plugins from a registry (P5) ([#568](https://github.com/wayhouse-proxy/wayhouse/issues/568)) ([565eaf1](https://github.com/wayhouse-proxy/wayhouse/commit/565eaf142380a147af4197a3547db2580c62eaf2))
* **ui:** fleet page for 500 nodes (FL1) ([#527](https://github.com/wayhouse-proxy/wayhouse/issues/527)) ([8b47b86](https://github.com/wayhouse-proxy/wayhouse/commit/8b47b861bcab3b0a28a064ca3ea76bbb449c372f))
* **ui:** follow-ups for tags, pools, min_proxy notes and plugin key rotation ([#726](https://github.com/wayhouse-proxy/wayhouse/issues/726)) ([23e9243](https://github.com/wayhouse-proxy/wayhouse/commit/23e92436fc688bc4262aa5f83e14b00681577b64))
* **ui:** install a plugin from a registry (P5-UI) ([#577](https://github.com/wayhouse-proxy/wayhouse/issues/577)) ([4c8952b](https://github.com/wayhouse-proxy/wayhouse/commit/4c8952b83bf4de05aab1300bdaff021baf136d7c))
* **ui:** interactive demo with an in-browser mock backend ([#547](https://github.com/wayhouse-proxy/wayhouse/issues/547)) ([712c07c](https://github.com/wayhouse-proxy/wayhouse/commit/712c07ce99997aa3276fbb5acd37258323a0cbe0))
* **ui:** light navigation rail in the light theme ([#545](https://github.com/wayhouse-proxy/wayhouse/issues/545)) ([3bc3c57](https://github.com/wayhouse-proxy/wayhouse/commit/3bc3c5734ba28c21dbe161fec7133177a9952b9c))
* **ui:** listeners and routes editor with patch-line diagram (A5a) ([#529](https://github.com/wayhouse-proxy/wayhouse/issues/529)) ([13f49a2](https://github.com/wayhouse-proxy/wayhouse/commit/13f49a21f12591cbdcb22107321ae726a3619e4f))
* **ui:** managed-by-file badge for plugin installs (P6-UI) ([#580](https://github.com/wayhouse-proxy/wayhouse/issues/580)) ([0999382](https://github.com/wayhouse-proxy/wayhouse/commit/0999382ff644c35191aad8e779ecb62dc1568121))
* **ui:** mark plugin routes with a plugin badge, kind and stale state ([#729](https://github.com/wayhouse-proxy/wayhouse/issues/729)) ([242f7c9](https://github.com/wayhouse-proxy/wayhouse/commit/242f7c997fb4253e4b295a2aa03194631364de24))
* **ui:** per-node feature view, plain flag names, inline clear, kill-switch runbook (F6b, F7) ([#572](https://github.com/wayhouse-proxy/wayhouse/issues/572)) ([20f40ec](https://github.com/wayhouse-proxy/wayhouse/commit/20f40ecd734a43881ab37dc5852ba8e2a46dcdb0))
* **ui:** plugin install wizard and install pages (P4) ([#518](https://github.com/wayhouse-proxy/wayhouse/issues/518)) ([424bd36](https://github.com/wayhouse-proxy/wayhouse/commit/424bd36dd7d7c7d334e256b0b8babed54990b9d0))
* **ui:** pools, backend sources and resolvers editors (A5b) ([#534](https://github.com/wayhouse-proxy/wayhouse/issues/534)) ([5e98cfb](https://github.com/wayhouse-proxy/wayhouse/commit/5e98cfbf79f7445a43dce666af9bff5dadcc54ec))
* **ui:** re-encrypt cluster secrets and ACME keys from the Secrets page ([#759](https://github.com/wayhouse-proxy/wayhouse/issues/759)) ([1e3e18e](https://github.com/wayhouse-proxy/wayhouse/commit/1e3e18ed8de7933d1aa603c6348424517128ce4f))
* **ui:** read one node's pools for the fleet inspector ([#528](https://github.com/wayhouse-proxy/wayhouse/issues/528)) ([#755](https://github.com/wayhouse-proxy/wayhouse/issues/755)) ([7fe574f](https://github.com/wayhouse-proxy/wayhouse/commit/7fe574ff9ed3e5755c954fb9fa1200eeaaf91f77))
* **ui:** Rotate key button for an origin's tunnel key ([#654](https://github.com/wayhouse-proxy/wayhouse/issues/654)) ([26e7973](https://github.com/wayhouse-proxy/wayhouse/commit/26e79738bf5c358f1f39a42dbf4dd66452ca17ac))
* **ui:** schema-driven config form and comment-preserving YAML patch layer (A3a) ([#495](https://github.com/wayhouse-proxy/wayhouse/issues/495)) ([22f7148](https://github.com/wayhouse-proxy/wayhouse/commit/22f7148915e86f071df98fa4d9a606be57431648))
* **ui:** search, filter and sort the sniffer and plugin catalogs ([#652](https://github.com/wayhouse-proxy/wayhouse/issues/652)) ([859c5e6](https://github.com/wayhouse-proxy/wayhouse/commit/859c5e607bc2970ce99bf8bd88dd465bc9393a35))
* **ui:** secrets page and move-to-secret-store (K1-UI) ([#576](https://github.com/wayhouse-proxy/wayhouse/issues/576)) ([ae91514](https://github.com/wayhouse-proxy/wayhouse/commit/ae91514d33d09850b8e7e582911c77540e79c7d2))
* **ui:** set the official registry signing key (R1) ([#575](https://github.com/wayhouse-proxy/wayhouse/issues/575)) ([339e617](https://github.com/wayhouse-proxy/wayhouse/commit/339e61742fe867c7d7187c915f19ad94d336443e))
* **ui:** Settings &gt; Appearance and Layout (stored themes and form layout) ([#510](https://github.com/wayhouse-proxy/wayhouse/issues/510)) ([c0d1304](https://github.com/wayhouse-proxy/wayhouse/commit/c0d13045720b1b431b5f02d0ed29326590303984))
* **ui:** shell, session role and the existing pages on the design system (U1b) ([#494](https://github.com/wayhouse-proxy/wayhouse/issues/494)) ([89aa4d2](https://github.com/wayhouse-proxy/wayhouse/commit/89aa4d26e1be60ddbdd5b5cb273507c22a6a903a))
* **ui:** stats charts and Overview, Listeners and Pools pages (E2) ([#504](https://github.com/wayhouse-proxy/wayhouse/issues/504)) ([1a3422b](https://github.com/wayhouse-proxy/wayhouse/commit/1a3422bb97c06fb4892da4333fa95f4b418ba446))
* **ui:** switch to park listeners, sources, resolvers and sites ([#782](https://github.com/wayhouse-proxy/wayhouse/issues/782)) ([065dc17](https://github.com/wayhouse-proxy/wayhouse/commit/065dc17e93752755e880cfa6111c56cc2d09c7fd))
* **ui:** web sites editor and ACME site writes (A5c) ([#538](https://github.com/wayhouse-proxy/wayhouse/issues/538)) ([4a3994b](https://github.com/wayhouse-proxy/wayhouse/commit/4a3994bdb585c509e645a5b9319371685521b0c8))
* **ui:** Web sites page shows the web sync status ([#727](https://github.com/wayhouse-proxy/wayhouse/issues/727)) ([d8d32c0](https://github.com/wayhouse-proxy/wayhouse/commit/d8d32c0d67e56437571d60890f593e50ce928b82))
* **wayhouse:** config schema and validate on the proxy admin API (S2c) ([#585](https://github.com/wayhouse-proxy/wayhouse/issues/585)) ([8a69876](https://github.com/wayhouse-proxy/wayhouse/commit/8a698767ce78cbf5ae28fb20299a4f60b78915b1))
* **wayhouse:** plugin routes on a file config with --plugin-overlay-url (S2b) ([#584](https://github.com/wayhouse-proxy/wayhouse/issues/584)) ([2e24133](https://github.com/wayhouse-proxy/wayhouse/commit/2e2413393af24b21be29df2a35eeb7ef784e76b7))


### Bug Fixes

* **acme:** DNS-01 visibility via authoritative nameservers, cleanup retry, --ca-file ([#706](https://github.com/wayhouse-proxy/wayhouse/issues/706)) ([011ddbf](https://github.com/wayhouse-proxy/wayhouse/commit/011ddbf0010ed4ddc3c3382eca5e7305b399df79))
* **aggregator:** refuse loopback admin_url unless --instance-url-allow lists it ([#621](https://github.com/wayhouse-proxy/wayhouse/issues/621)) ([b05f718](https://github.com/wayhouse-proxy/wayhouse/commit/b05f7185e0a043c769885b6839d23050eff69b9c))
* **ci:** atomic keygen, latest never moves backwards, checksummed kubeconform ([#611](https://github.com/wayhouse-proxy/wayhouse/issues/611)) ([7efeeae](https://github.com/wayhouse-proxy/wayhouse/commit/7efeeaee3f2ec3a102751607ff61d0de6aa84400))
* **ci:** clear the open Trivy and CodeQL alerts ([#614](https://github.com/wayhouse-proxy/wayhouse/issues/614)) ([4e19d3c](https://github.com/wayhouse-proxy/wayhouse/commit/4e19d3c0acb6b6fb7397d198c043721e9472681f))
* **config:** tell "nothing to hide" from "could not redact" ([#794](https://github.com/wayhouse-proxy/wayhouse/issues/794)) ([fad6441](https://github.com/wayhouse-proxy/wayhouse/commit/fad6441b148fd7b7970c4efcf8df372bdd0fff09))
* **config:** validate refuses configs a proxy would refuse to boot ([#590](https://github.com/wayhouse-proxy/wayhouse/issues/590), [#598](https://github.com/wayhouse-proxy/wayhouse/issues/598)) ([#604](https://github.com/wayhouse-proxy/wayhouse/issues/604)) ([3857aa5](https://github.com/wayhouse-proxy/wayhouse/commit/3857aa54736734682f82205044c8a4b45c57f121))
* controller, HA and UI lows from the pre-0.4.0 analysis ([#680](https://github.com/wayhouse-proxy/wayhouse/issues/680)) ([#708](https://github.com/wayhouse-proxy/wayhouse/issues/708)) ([f31a3c2](https://github.com/wayhouse-proxy/wayhouse/commit/f31a3c2bb3ab28e9b5f24921e6b2db9702f8c670))
* **controller:** a failed grant after a prefix claim releases the name ([#702](https://github.com/wayhouse-proxy/wayhouse/issues/702)) ([61d3e8c](https://github.com/wayhouse-proxy/wayhouse/commit/61d3e8ca86a0f785b09aa95c491846b67e735b66))
* **controller:** a prefix enrollment code cannot take over an enrolled name ([#686](https://github.com/wayhouse-proxy/wayhouse/issues/686)) ([3cf3b09](https://github.com/wayhouse-proxy/wayhouse/commit/3cf3b090035c354c13e44269567615e886622d12))
* **controller:** ACME gateway names, plugin CIDR and binding limits, cleanup nits ([#719](https://github.com/wayhouse-proxy/wayhouse/issues/719)) ([e3f554b](https://github.com/wayhouse-proxy/wayhouse/commit/e3f554b454de236fc1bff82c9252e5a3d0ee57d8))
* **controller:** atomic prefix-name check; a taken name does not burn attempts ([#701](https://github.com/wayhouse-proxy/wayhouse/issues/701)) ([fbb4051](https://github.com/wayhouse-proxy/wayhouse/commit/fbb4051f9cfb56d3f0eab4e8b657f3bc98028e81))
* **controller:** BB1 safety follow-ups for feature overrides and plugin config edits ([#551](https://github.com/wayhouse-proxy/wayhouse/issues/551)) ([6bd772d](https://github.com/wayhouse-proxy/wayhouse/commit/6bd772ded74739064d88ed253bdc3e2b841d21b7))
* **controller:** cap the intent and plugin-route streams ([#757](https://github.com/wayhouse-proxy/wayhouse/issues/757)) ([01c9bf1](https://github.com/wayhouse-proxy/wayhouse/commit/01c9bf16a5f8183e9aea2da6658bbde6b77dc3c2))
* **controller:** check a saved filter's shape where the PUT is taken ([#791](https://github.com/wayhouse-proxy/wayhouse/issues/791)) ([988264f](https://github.com/wayhouse-proxy/wayhouse/commit/988264faf66ed8e0122ee524751b80079e0a753b))
* **controller:** confirm-and-revert for canary promote; a canary no longer ends a live trial ([#591](https://github.com/wayhouse-proxy/wayhouse/issues/591)) ([#608](https://github.com/wayhouse-proxy/wayhouse/issues/608)) ([0c91727](https://github.com/wayhouse-proxy/wayhouse/commit/0c917276cf1b565e253fe62f1e96d9ae310f2c35))
* **controller:** create a new data directory owner-only ([#781](https://github.com/wayhouse-proxy/wayhouse/issues/781)) ([c3003f0](https://github.com/wayhouse-proxy/wayhouse/commit/c3003f0d60cd829cf4d018e01580172f3595b55c))
* **controller:** create the data dir 0700 atomically, warn on a loose one, 0600 db file ([#784](https://github.com/wayhouse-proxy/wayhouse/issues/784)) ([c46917e](https://github.com/wayhouse-proxy/wayhouse/commit/c46917eb24a903fbd35d721553f02b02dbeec1f3))
* **controller:** deleting an origin revokes its token and tunnel keys ([#682](https://github.com/wayhouse-proxy/wayhouse/issues/682)) ([8fa825e](https://github.com/wayhouse-proxy/wayhouse/commit/8fa825e7b5d2550279ea844660d701cd90c88a43))
* **controller:** fold saved-filter review nits ([#788](https://github.com/wayhouse-proxy/wayhouse/issues/788)) ([2bf42e2](https://github.com/wayhouse-proxy/wayhouse/commit/2bf42e2fceca08255aa557ec36f00081ddc62b1c))
* **controller:** fold the [#789](https://github.com/wayhouse-proxy/wayhouse/issues/789), [#790](https://github.com/wayhouse-proxy/wayhouse/issues/790) and [#792](https://github.com/wayhouse-proxy/wayhouse/issues/792) review items ([#793](https://github.com/wayhouse-proxy/wayhouse/issues/793)) ([53d1878](https://github.com/wayhouse-proxy/wayhouse/commit/53d1878be72eded8deb38e0c18b17ad9a3c597fb))
* **controller:** harden the cert command after [#772](https://github.com/wayhouse-proxy/wayhouse/issues/772) review ([#776](https://github.com/wayhouse-proxy/wayhouse/issues/776)) ([c76f2d3](https://github.com/wayhouse-proxy/wayhouse/commit/c76f2d3120965fd0f99e5b0557fc5be2da94b464))
* **controller:** keep enrollment from bricking on full stores ([#687](https://github.com/wayhouse-proxy/wayhouse/issues/687)) ([d2caaa2](https://github.com/wayhouse-proxy/wayhouse/commit/d2caaa2091e063115597ba7bc8e7762ffe2532df))
* **controller:** make a step-up nonce single-use across the cluster ([#792](https://github.com/wayhouse-proxy/wayhouse/issues/792)) ([3b91085](https://github.com/wayhouse-proxy/wayhouse/commit/3b91085a815a6450bc6bc4545a9769df3756131b))
* **controller:** plugin API store calls run on the blocking pool ([#693](https://github.com/wayhouse-proxy/wayhouse/issues/693)) ([f3435d1](https://github.com/wayhouse-proxy/wayhouse/commit/f3435d1933a49d3dd1ed13621c9d919fb020f347))
* **controller:** plugin hardening bundle before registry install (PH1) ([#567](https://github.com/wayhouse-proxy/wayhouse/issues/567)) ([d107d8d](https://github.com/wayhouse-proxy/wayhouse/commit/d107d8dd725d58310df81c335cf7e13b083b9160))
* **controller:** retry a key file that failed to load; secret PUTs check the active key ([#610](https://github.com/wayhouse-proxy/wayhouse/issues/610)) ([37f35ec](https://github.com/wayhouse-proxy/wayhouse/commit/37f35ecb6dc8bade56d2715f7522acfbef374069))
* **controller:** revoking an old spent code spares a re-enrolled host ([#699](https://github.com/wayhouse-proxy/wayhouse/issues/699)) ([28b298e](https://github.com/wayhouse-proxy/wayhouse/commit/28b298e6d1586a29857bfce8efc1fda5d8a20983))
* **controller:** rewrap cluster secrets on key rotation ([#603](https://github.com/wayhouse-proxy/wayhouse/issues/603)) ([fd9b59f](https://github.com/wayhouse-proxy/wayhouse/commit/fd9b59ff4aac08356d11e34f83e6ef0553f3eff3))
* **controller:** seal a re-stored tunnel key above its stored revision ([#790](https://github.com/wayhouse-proxy/wayhouse/issues/790)) ([0c0f5a4](https://github.com/wayhouse-proxy/wayhouse/commit/0c0f5a43efe206d392d4e05b0754f2df4f64ad66))
* **controller:** stop re-scanning every stored revision on each config write ([#800](https://github.com/wayhouse-proxy/wayhouse/issues/800)) ([8112bc5](https://github.com/wayhouse-proxy/wayhouse/commit/8112bc50a5f0e0c29a823ff00414f56873659fef))
* **controller:** tunnel keys get their own cap; atomic key write on redeem ([#703](https://github.com/wayhouse-proxy/wayhouse/issues/703)) ([46e63e8](https://github.com/wayhouse-proxy/wayhouse/commit/46e63e80b34aa7fb131dd78fc0a694a79145609e))
* **core:** atomic override save, one-open key file check, escaped audit actor ([#722](https://github.com/wayhouse-proxy/wayhouse/issues/722)) ([43683f1](https://github.com/wayhouse-proxy/wayhouse/commit/43683f108ea6eb45750c67cf857fa7f939b17f33))
* **core:** back off after 64 dropped-connection accept errors in a row ([#720](https://github.com/wayhouse-proxy/wayhouse/issues/720)) ([036876d](https://github.com/wayhouse-proxy/wayhouse/commit/036876dfe08cc287092fb7409f8b2b9abd2c21a7))
* **core:** do not pause accept for errors of one dropped connection ([#718](https://github.com/wayhouse-proxy/wayhouse/issues/718)) ([2485568](https://github.com/wayhouse-proxy/wayhouse/commit/24855687cb2069fab7f3dd3dbefb1fcef7aa8a97))
* **core:** gossip votes expire, config and registry subscribers are bounded ([#716](https://github.com/wayhouse-proxy/wayhouse/issues/716)) ([8a10f3c](https://github.com/wayhouse-proxy/wayhouse/commit/8a10f3c501fb58b53094bf2d4bdaa69dbbf4925e))
* **core:** idle timeout for the intent, parent and plugin-overlay SSE readers ([#616](https://github.com/wayhouse-proxy/wayhouse/issues/616)) ([084e271](https://github.com/wayhouse-proxy/wayhouse/commit/084e271de16c4da99bd8816ee4f09a719c33766b))
* **core:** rate limiter per-net first; agent validates tunnel address ([#609](https://github.com/wayhouse-proxy/wayhouse/issues/609)) ([13dff16](https://github.com/wayhouse-proxy/wayhouse/commit/13dff16622d42c3701ac1baea21befd3fd056d15))
* **core:** read a TLS ClientHello that spans several records ([#739](https://github.com/wayhouse-proxy/wayhouse/issues/739)) ([605dd49](https://github.com/wayhouse-proxy/wayhouse/commit/605dd49189014c04d60f1ee0f8d0ea093c83fcef))
* **core:** route UDP sessions with a sniffer off the receive loop ([#737](https://github.com/wayhouse-proxy/wayhouse/issues/737)) ([0923b2f](https://github.com/wayhouse-proxy/wayhouse/commit/0923b2f358b749b5ce82de3bb3abc0e3b5bbb9be))
* **core:** run TCP sniffers on the blocking pool ([#736](https://github.com/wayhouse-proxy/wayhouse/issues/736)) ([1b98de7](https://github.com/wayhouse-proxy/wayhouse/commit/1b98de70713ccfcfb88a6b24558f425e0e37435a))
* **core:** secret store O_EXCL and lock; raft auth before protocol gate; override re-check ([#613](https://github.com/wayhouse-proxy/wayhouse/issues/613)) ([d7e1e95](https://github.com/wayhouse-proxy/wayhouse/commit/d7e1e957e704696a2acc69fb4ba0769f5d4b3058))
* **core:** SSE idle timeout for subscribers; per-source limiter survives a respawn ([#615](https://github.com/wayhouse-proxy/wayhouse/issues/615)) ([fd46aac](https://github.com/wayhouse-proxy/wayhouse/commit/fd46aac23cda3e29e4ddfb9e530933220ce47595))
* **deploy:** solo bundle key volumes per service and no token in the seed command ([#679](https://github.com/wayhouse-proxy/wayhouse/issues/679)) ([#710](https://github.com/wayhouse-proxy/wayhouse/issues/710)) ([16e75bb](https://github.com/wayhouse-proxy/wayhouse/commit/16e75bb303cabfb18d68cb3a211ba2bc2821fd0b))
* **deploy:** token files for web-sync, stray control credentials, UI static dir ([#679](https://github.com/wayhouse-proxy/wayhouse/issues/679)) ([#709](https://github.com/wayhouse-proxy/wayhouse/issues/709)) ([3b1e361](https://github.com/wayhouse-proxy/wayhouse/commit/3b1e361afc8ee791c79296e1f308dbd15b6841a5))
* **deps:** bump wasmtime to 48.0.7 for CVE-2026-115893 ([#445](https://github.com/wayhouse-proxy/wayhouse/issues/445)) ([f258efa](https://github.com/wayhouse-proxy/wayhouse/commit/f258efab25b68ce4b7a430d41c21516316afbfc5))
* **enroll:** escape the audit actor everywhere and document revoke limits ([#766](https://github.com/wayhouse-proxy/wayhouse/issues/766)) ([caef2fa](https://github.com/wayhouse-proxy/wayhouse/commit/caef2fa2cd0d117edd3ecff1ce4610b2a6d4945f))
* **enroll:** hand a replica's TLS key to systemd as a credential ([#691](https://github.com/wayhouse-proxy/wayhouse/issues/691)) ([e0e9a65](https://github.com/wayhouse-proxy/wayhouse/commit/e0e9a6595d0408462346e30b0058d45772bb6670))
* **enroll:** pin check on the parsed URL, UI install needs a login, data dir trust ([#707](https://github.com/wayhouse-proxy/wayhouse/issues/707)) ([4f137d4](https://github.com/wayhouse-proxy/wayhouse/commit/4f137d4a28626277105fff7456cec9eac9681707))
* **enroll:** replica installs refuse a stray tls-key; verify-plugin tests ([#705](https://github.com/wayhouse-proxy/wayhouse/issues/705)) ([3fcd271](https://github.com/wayhouse-proxy/wayhouse/commit/3fcd271bac1f340b4125554419ac81f5d24ad042))
* H0b free-port test helper, redb write-rate measurement, ACME backoff on site change ([#557](https://github.com/wayhouse-proxy/wayhouse/issues/557)) ([56749b1](https://github.com/wayhouse-proxy/wayhouse/commit/56749b1599525a405f182ba91068cc3e22b78466))
* **http:** an upgraded connection keeps its slot in the connection cap ([#769](https://github.com/wayhouse-proxy/wayhouse/issues/769)) ([fb76c07](https://github.com/wayhouse-proxy/wayhouse/commit/fb76c073cecb848cd23193d9aa2cd6ddccfd3e37))
* **http:** close connections with no request in flight for 60 s ([#741](https://github.com/wayhouse-proxy/wayhouse/issues/741)) ([381610a](https://github.com/wayhouse-proxy/wayhouse/commit/381610a96b22243888265c8647757c93666681de))
* **http:** decide the plain-http bearer guard from url::Url ([#681](https://github.com/wayhouse-proxy/wayhouse/issues/681)) ([6ff2e7f](https://github.com/wayhouse-proxy/wayhouse/commit/6ff2e7f1db6900838e604594cc486b9599e59df4))
* **http:** keepalive and a user timeout on accepted streams ([#761](https://github.com/wayhouse-proxy/wayhouse/issues/761)) ([388adbb](https://github.com/wayhouse-proxy/wayhouse/commit/388adbb19e57845b96128b72eeb6a9465834ce5c))
* **k8s:** one enrollment code Secret per role in the enrolled overlay ([#690](https://github.com/wayhouse-proxy/wayhouse/issues/690)) ([5d2bac4](https://github.com/wayhouse-proxy/wayhouse/commit/5d2bac4e6e27413b8c2c9433267a0061681aea2b))
* **plugin-host:** keep partial logs on a failed call, own error for worker death ([#694](https://github.com/wayhouse-proxy/wayhouse/issues/694)) ([1fd1066](https://github.com/wayhouse-proxy/wayhouse/commit/1fd1066d1ad6b9a88a1bef41eeb5d1279a842360))
* **plugins:** refused http request clears the old answer; bounded copies; repeated headers joined ([#622](https://github.com/wayhouse-proxy/wayhouse/issues/622)) ([495b79b](https://github.com/wayhouse-proxy/wayhouse/commit/495b79baea794265846989d9ddc65da095cc1f3b))
* **plugins:** stale tick record, HTTP vs epoch deadline, abandoned pool jobs ([#607](https://github.com/wayhouse-proxy/wayhouse/issues/607)) ([1db3906](https://github.com/wayhouse-proxy/wayhouse/commit/1db39068fb56f7804ac6a4912d2541c2763e8d23))
* **proxy:** a failed key fetch keeps the installed tunnel peer; one failed fetch per stream ([#700](https://github.com/wayhouse-proxy/wayhouse/issues/700)) ([64c3493](https://github.com/wayhouse-proxy/wayhouse/commit/64c349385798afb78f302751ee2826996d9bc70c))
* **proxy:** bound the sealed-PSK fetch in the tunnel-peer loop ([#683](https://github.com/wayhouse-proxy/wayhouse/issues/683)) ([72f37d0](https://github.com/wayhouse-proxy/wayhouse/commit/72f37d09f98f945f4f0c8de1bc7ed1a77b7b6a8a))
* **registry:** carry schema 1 versions forward without their pre-claim signatures ([#733](https://github.com/wayhouse-proxy/wayhouse/issues/733)) ([5e842d0](https://github.com/wayhouse-proxy/wayhouse/commit/5e842d0c4a46c0e571e6f755d57c95236955cd3d))
* **registry:** cross-kind duplicate conflict, canonical ABI, stable-only default pick ([#623](https://github.com/wayhouse-proxy/wayhouse/issues/623)) ([1ebfaab](https://github.com/wayhouse-proxy/wayhouse/commit/1ebfaab07c7c88d236932f41bd0736ebf46048fa))
* **secrets:** bound X-Actor, zeroize resolved secrets ([#624](https://github.com/wayhouse-proxy/wayhouse/issues/624)) ([cca7afc](https://github.com/wayhouse-proxy/wayhouse/commit/cca7afcf82e2002d760e1439f44e2c216f9e0f31))
* **secrets:** remove the temp store file on any write failure ([#626](https://github.com/wayhouse-proxy/wayhouse/issues/626)) ([92ef21f](https://github.com/wayhouse-proxy/wayhouse/commit/92ef21fd4a9c8eb8dd144c9454ffc3f3a5c36b68))
* **secrets:** review nits of [#765](https://github.com/wayhouse-proxy/wayhouse/issues/765) ([#795](https://github.com/wayhouse-proxy/wayhouse/issues/795)) ([5da6e34](https://github.com/wayhouse-proxy/wayhouse/commit/5da6e34bd353843300aaabc6157d0c3dca8661e3))
* **secrets:** scrub watermark, reload retry typing and secret-set input checks ([#765](https://github.com/wayhouse-proxy/wayhouse/issues/765)) ([eab1d53](https://github.com/wayhouse-proxy/wayhouse/commit/eab1d536768fcd1434ac84cebdb59d398455ef68))
* **security:** bump undici, patch go-jose, drop curl from Caddy image ([#530](https://github.com/wayhouse-proxy/wayhouse/issues/530)) ([588fb2d](https://github.com/wayhouse-proxy/wayhouse/commit/588fb2da793918f1a1368b60c0d424b8d3a6b0d9))
* **security:** clear the CodeQL deserialization and request-forgery alerts ([#803](https://github.com/wayhouse-proxy/wayhouse/issues/803)) ([68ee301](https://github.com/wayhouse-proxy/wayhouse/commit/68ee301106521c48951b5b22096f263283190fd4))
* **tunnel:** run the e2e lab with a token and refuse tunnel keys without one ([#680](https://github.com/wayhouse-proxy/wayhouse/issues/680)) ([#711](https://github.com/wayhouse-proxy/wayhouse/issues/711)) ([c5603d3](https://github.com/wayhouse-proxy/wayhouse/commit/c5603d36111027bcbed77e2d7fa182618769a784))
* **ui:** check the secret size in bytes before sending, compute the rename warning once ([#778](https://github.com/wayhouse-proxy/wayhouse/issues/778)) ([e73c55f](https://github.com/wayhouse-proxy/wayhouse/commit/e73c55f17231a6a39d97a310e90575f3f69d1bbc))
* **ui:** demo-found problems: trial bar text, fleet name wrap, option labels ([#550](https://github.com/wayhouse-proxy/wayhouse/issues/550)) ([b270e10](https://github.com/wayhouse-proxy/wayhouse/commit/b270e109fe112f1f68f157f9d6b880c003f46643))
* **ui:** fold [#778](https://github.com/wayhouse-proxy/wayhouse/issues/778) and [#782](https://github.com/wayhouse-proxy/wayhouse/issues/782) review nits (viewer nav, focus, parked marker) ([#786](https://github.com/wayhouse-proxy/wayhouse/issues/786)) ([8c4af41](https://github.com/wayhouse-proxy/wayhouse/commit/8c4af41f155e9c2b83b94f2a8b32b03ea6d2b2ba))
* **ui:** hide inline secrets from config reads below Admin ([#789](https://github.com/wayhouse-proxy/wayhouse/issues/789)) ([300a3ee](https://github.com/wayhouse-proxy/wayhouse/commit/300a3ee5b35f4954727e6779a52d8571a2d9965c))
* **ui:** locked settings writes, rev on confirm/undo, viewer-first eviction ([#620](https://github.com/wayhouse-proxy/wayhouse/issues/620)) ([dc73500](https://github.com/wayhouse-proxy/wayhouse/commit/dc735005ecb02139c546d94b952dec4ddd44f558))
* **ui:** log ACME write outcomes and gateway name ([#561](https://github.com/wayhouse-proxy/wayhouse/issues/561)) ([#747](https://github.com/wayhouse-proxy/wayhouse/issues/747)) ([1857cf2](https://github.com/wayhouse-proxy/wayhouse/commit/1857cf26c4371d8dfde5667d7bb6ffead4e15aa0))
* **ui:** login delay no longer lets one client lock out a username ([#695](https://github.com/wayhouse-proxy/wayhouse/issues/695)) ([5d01419](https://github.com/wayhouse-proxy/wayhouse/commit/5d0141948d66e08a0aceb4165cfd4cfdf0170752))
* **ui:** make light-mode warn amber instead of brown ([#536](https://github.com/wayhouse-proxy/wayhouse/issues/536)) ([deb8805](https://github.com/wayhouse-proxy/wayhouse/commit/deb8805ee2edcee26dff754f4cbea389e5f35ac6))
* **ui:** no upstream URLs in 502s, escaped audit fields, no flag values for Viewers ([#619](https://github.com/wayhouse-proxy/wayhouse/issues/619)) ([55a2828](https://github.com/wayhouse-proxy/wayhouse/commit/55a28284985210a2802ce83f1179d31c1885d533))
* **ui:** open client routes from their URL ([#522](https://github.com/wayhouse-proxy/wayhouse/issues/522)) ([be91409](https://github.com/wayhouse-proxy/wayhouse/commit/be914097eeee05e3daa366ada6c4e153d056ca2e))
* **ui:** per-username login delay instead of a lockout bucket ([#629](https://github.com/wayhouse-proxy/wayhouse/issues/629)) ([a19c63a](https://github.com/wayhouse-proxy/wayhouse/commit/a19c63ad5f6465e8490e36a0e10db38cc58ec294))
* **ui:** plugin page nits ([#520](https://github.com/wayhouse-proxy/wayhouse/issues/520)) ([#743](https://github.com/wayhouse-proxy/wayhouse/issues/743)) ([1d8d491](https://github.com/wayhouse-proxy/wayhouse/commit/1d8d4911cd98a8ea1b62a1be7389225235cf05c6))
* **ui:** refuse an empty or short --ui-password ([#592](https://github.com/wayhouse-proxy/wayhouse/issues/592)) ([#606](https://github.com/wayhouse-proxy/wayhouse/issues/606)) ([7bff85e](https://github.com/wayhouse-proxy/wayhouse/commit/7bff85e515e18b88533cfd056119707771f11e66))
* **ui:** share diagram Mark, clip long backend addresses ([#535](https://github.com/wayhouse-proxy/wayhouse/issues/535)) ([#744](https://github.com/wayhouse-proxy/wayhouse/issues/744)) ([11fc4b2](https://github.com/wayhouse-proxy/wayhouse/commit/11fc4b256a01b5fdd013acd1b463e2fdc4d59225))
* **ui:** tables, fleet and charts defects (UB-1) ([#552](https://github.com/wayhouse-proxy/wayhouse/issues/552)) ([143753b](https://github.com/wayhouse-proxy/wayhouse/commit/143753b8fa0fee09ba46857589207102254c6d38))
* **ui:** tighten sniffer registry trust (admin-only list, signed official, restore official) ([#605](https://github.com/wayhouse-proxy/wayhouse/issues/605)) ([cbd0f1b](https://github.com/wayhouse-proxy/wayhouse/commit/cbd0f1bdab61eceffe54c02e92a3806435d10a11))
* **ui:** trial bar and apply dialog nits ([#523](https://github.com/wayhouse-proxy/wayhouse/issues/523)) ([#750](https://github.com/wayhouse-proxy/wayhouse/issues/750)) ([676f2a6](https://github.com/wayhouse-proxy/wayhouse/commit/676f2a632bbecb1087d18074b650c52fd19f005b))
* **ui:** UB-2 UI nit batch ([#498](https://github.com/wayhouse-proxy/wayhouse/issues/498), [#520](https://github.com/wayhouse-proxy/wayhouse/issues/520), [#523](https://github.com/wayhouse-proxy/wayhouse/issues/523), [#532](https://github.com/wayhouse-proxy/wayhouse/issues/532), [#535](https://github.com/wayhouse-proxy/wayhouse/issues/535), [#539](https://github.com/wayhouse-proxy/wayhouse/issues/539)) ([#558](https://github.com/wayhouse-proxy/wayhouse/issues/558)) ([e7f8204](https://github.com/wayhouse-proxy/wayhouse/commit/e7f8204a6edd7f95ac499539b3b5cffa455d0d2b))
* **ui:** UB-3 static serving, ACME write hardening, revoke gateway ([#523](https://github.com/wayhouse-proxy/wayhouse/issues/523), [#539](https://github.com/wayhouse-proxy/wayhouse/issues/539), [#542](https://github.com/wayhouse-proxy/wayhouse/issues/542)) ([#560](https://github.com/wayhouse-proxy/wayhouse/issues/560)) ([02f012b](https://github.com/wayhouse-proxy/wayhouse/commit/02f012b11bfb3020f0ec7816752a503a2fcaa7c3))
* **ui:** UP2 polish tail ([#546](https://github.com/wayhouse-proxy/wayhouse/issues/546), [#537](https://github.com/wayhouse-proxy/wayhouse/issues/537), [#548](https://github.com/wayhouse-proxy/wayhouse/issues/548), [#491](https://github.com/wayhouse-proxy/wayhouse/issues/491)) ([#563](https://github.com/wayhouse-proxy/wayhouse/issues/563)) ([7956a48](https://github.com/wayhouse-proxy/wayhouse/commit/7956a48a6a894676932a2218595a30a297f39a42))


### Performance Improvements

* **core:** keep an uncapped listener's accepts off the source-limiter lock ([#768](https://github.com/wayhouse-proxy/wayhouse/issues/768)) ([c828e76](https://github.com/wayhouse-proxy/wayhouse/commit/c828e7647218a48bb251d81d74eb5e00cf59cacf))

## [0.3.0](https://github.com/wayhouse-proxy/wayhouse/compare/v0.2.0...v0.3.0) (2026-10-23)


### ⚠ BREAKING CHANGES

* **controller:** replace sled with redb ([#428](https://github.com/wayhouse-proxy/wayhouse/issues/428))

### Features

* **acme:** cargo feature to build the controller without ACME issuance ([#393](https://github.com/wayhouse-proxy/wayhouse/issues/393)) ([7f464a2](https://github.com/wayhouse-proxy/wayhouse/commit/7f464a2d90d612c2ce2e6b14fa6fb26b5dcb4621))
* **acme:** controller-managed ACME certificates, slice 1 (sites, sealed store, issuance loop) ([#389](https://github.com/wayhouse-proxy/wayhouse/issues/389)) ([c23a8a4](https://github.com/wayhouse-proxy/wayhouse/commit/c23a8a43b1df58ca24cbb51230d42cf5c38cfd3a))
* **acme:** external account binding and CNAME-delegated challenge zones ([#397](https://github.com/wayhouse-proxy/wayhouse/issues/397)) ([fb35d7c](https://github.com/wayhouse-proxy/wayhouse/commit/fb35d7cb350fe759d407c6ac82adee1eef68b757))
* **acme:** gateway tokens, bundle endpoints and wayhouse-certsync ([#395](https://github.com/wayhouse-proxy/wayhouse/issues/395)) ([51e95b6](https://github.com/wayhouse-proxy/wayhouse/commit/51e95b672eb89464e9d44db297e2504c356d339b))
* **acme:** HTTP-01 challenges answered from replicated entries ([#398](https://github.com/wayhouse-proxy/wayhouse/issues/398)) ([b81cd96](https://github.com/wayhouse-proxy/wayhouse/commit/b81cd963433c1ef22b0d34355af1b07a25dc1381))
* **acme:** on_acme_dns plugin trigger and DNS-01 solver ([#391](https://github.com/wayhouse-proxy/wayhouse/issues/391)) ([1434b8a](https://github.com/wayhouse-proxy/wayhouse/commit/1434b8af21f56c1e5b6018cbf9d27b8721fb22e5))
* **config:** web section with sites, upstreams and validation ([#371](https://github.com/wayhouse-proxy/wayhouse/issues/371)) ([fb4210d](https://github.com/wayhouse-proxy/wayhouse/commit/fb4210d3109b144c558aaf3f452144c8c79af354))
* **plugin:** port-based routing for plugins ([#432](https://github.com/wayhouse-proxy/wayhouse/issues/432)) ([8982e76](https://github.com/wayhouse-proxy/wayhouse/commit/8982e761ecd24a142cec927e84466836226f1828))
* **ui:** certificates page for ACME sites and gateways ([#400](https://github.com/wayhouse-proxy/wayhouse/issues/400)) ([49007ac](https://github.com/wayhouse-proxy/wayhouse/commit/49007ac8b8d459d2187dc753dbe3efcb1db9de5b))
* **web:** forward ACME HTTP-01 challenges to the controller ([#399](https://github.com/wayhouse-proxy/wayhouse/issues/399)) ([de03c5f](https://github.com/wayhouse-proxy/wayhouse/commit/de03c5ff27369348945b97c7ad4d37006c3be44c))
* **web:** licence notices, module licence check and web nits ([#387](https://github.com/wayhouse-proxy/wayhouse/issues/387)) ([ae6358e](https://github.com/wayhouse-proxy/wayhouse/commit/ae6358eb11f671501349179df0261f6176161b81))
* **web:** loopback listeners for via-wayhouse upstreams, GET /web and end-to-end tests ([#380](https://github.com/wayhouse-proxy/wayhouse/issues/380)) ([b0cb198](https://github.com/wayhouse-proxy/wayhouse/commit/b0cb1985e50c08aad627f770786d87e436230f31))
* **web:** wayhouse-web-sync and wayhouse-caddy image ([#384](https://github.com/wayhouse-proxy/wayhouse/issues/384)) ([827d91f](https://github.com/wayhouse-proxy/wayhouse/commit/827d91f09715b0c10b919c1fab8621c48fa50a6d))


### Bug Fixes

* **acme:** rewrap account and certificate keys on key rotation ([#413](https://github.com/wayhouse-proxy/wayhouse/issues/413)) ([9649d91](https://github.com/wayhouse-proxy/wayhouse/commit/9649d918ba55f8e14997a41dd2d8236d8995c045))
* **acme:** wait one poll interval before the first TXT lookup (mitigation) ([#407](https://github.com/wayhouse-proxy/wayhouse/issues/407)) ([bfdd6c6](https://github.com/wayhouse-proxy/wayhouse/commit/bfdd6c62ba314ba980a51f4d943d3ae630c4511d))
* certsync downgrade, repair and startup reload; registry IPv6 authority; fleet port claims ([#405](https://github.com/wayhouse-proxy/wayhouse/issues/405)) ([46b1b90](https://github.com/wayhouse-proxy/wayhouse/commit/46b1b9013cd9846c25a960bf0f79b96e74aead8d))
* close the stale-claim race, bound the PEM check, document certsync with native TLS ([#406](https://github.com/wayhouse-proxy/wayhouse/issues/406)) ([7c3895a](https://github.com/wayhouse-proxy/wayhouse/commit/7c3895a49c978612c8546eb1bf4db537fa212c20))
* **core:** rate limit the ACME bundle routes per source address ([#427](https://github.com/wayhouse-proxy/wayhouse/issues/427)) ([f8df3b6](https://github.com/wayhouse-proxy/wayhouse/commit/f8df3b63c3d19c16e031b3fef0b8f147e40a062b))
* **core:** review nits before 0.3.0 (rate limit, redb, port routes, UDP send path) ([#436](https://github.com/wayhouse-proxy/wayhouse/issues/436)) ([a9253c5](https://github.com/wayhouse-proxy/wayhouse/commit/a9253c595ae078ef641e47be5a9d801d6a822b98))
* **deps:** patch rustls and wasmtime advisories, document accepted unmaintained warnings ([#376](https://github.com/wayhouse-proxy/wayhouse/issues/376)) ([fe64ece](https://github.com/wayhouse-proxy/wayhouse/commit/fe64ecea5c1e88fae5c13f9c87e78b36fb4ad556))
* low-severity hardening from the 2026-10-22 review and web config nits ([#415](https://github.com/wayhouse-proxy/wayhouse/issues/415)) ([4284280](https://github.com/wayhouse-proxy/wayhouse/commit/42842801b05b3ce1d25a6c956d1eae26c5ed76f0))
* review follow-ups for ACME EAB, certsync, web-sync and the Certificates page ([#416](https://github.com/wayhouse-proxy/wayhouse/issues/416)) ([d1b2a0a](https://github.com/wayhouse-proxy/wayhouse/commit/d1b2a0a5c6eadb39d6dec47901901a85fd4c9448))
* **security:** build wayhouse-caddy with patched Go and x/net; bump vite ([#412](https://github.com/wayhouse-proxy/wayhouse/issues/412)) ([b917184](https://github.com/wayhouse-proxy/wayhouse/commit/b91718417d9dd0e967f614c8ca65ae7e06aa5a9a))


### Performance Improvements

* **core:** drop per-call heap allocations on the UDP send path ([#434](https://github.com/wayhouse-proxy/wayhouse/issues/434)) ([0051dd2](https://github.com/wayhouse-proxy/wayhouse/commit/0051dd2c7f2e73df899b2144d1b0e4f0ab9b26b0))


### Code Refactoring

* **controller:** replace sled with redb ([#428](https://github.com/wayhouse-proxy/wayhouse/issues/428)) ([a50d0d5](https://github.com/wayhouse-proxy/wayhouse/commit/a50d0d51ceb0169bdd5d00c8e843bcc6f7ca691a))

## [0.2.0](https://github.com/wayhouse-proxy/wayhouse/compare/v0.1.0...v0.2.0) (2026-10-15)


### ⚠ BREAKING CHANGES

* move the bundled sniffers to wayhouse-proxy/sniffers ([#245](https://github.com/wayhouse-proxy/wayhouse/issues/245))

### Features

* **plugin:** bound module compilation and add a conformance check ([#267](https://github.com/wayhouse-proxy/wayhouse/issues/267)) ([2d8744e](https://github.com/wayhouse-proxy/wayhouse/commit/2d8744ebb0f4419ee5633279f4e667aea40ff6a9))
* **plugin:** module replication, secrets with http, routes, webhooks and events ([#287](https://github.com/wayhouse-proxy/wayhouse/issues/287)) ([4cded9c](https://github.com/wayhouse-proxy/wayhouse/commit/4cded9ca532ebcfb9a1bb2172b7fae09ee8792f1))
* **plugin:** plugin ABI crate and host runtime with on_timer, log and state ([#264](https://github.com/wayhouse-proxy/wayhouse/issues/264)) ([f568aba](https://github.com/wayhouse-proxy/wayhouse/commit/f568aba039ba96aab1bd88fdbb29e71a27809d46))
* **plugin:** plugin install store and admin API on the standalone controller ([#269](https://github.com/wayhouse-proxy/wayhouse/issues/269)) ([1eace8e](https://github.com/wayhouse-proxy/wayhouse/commit/1eace8eeb23cd5cb526dd867d1237db860e6c304))
* **plugin:** replicate plugin installs and state through the HA state machine ([#281](https://github.com/wayhouse-proxy/wayhouse/issues/281)) ([7ca15b1](https://github.com/wayhouse-proxy/wayhouse/commit/7ca15b10c4ed44bac2e86edfabe823ad85916fad))
* **plugin:** serve /plugins on HA controllers and tick on the Raft leader ([#283](https://github.com/wayhouse-proxy/wayhouse/issues/283)) ([238fb31](https://github.com/wayhouse-proxy/wayhouse/commit/238fb31e3be97e5c58caec30bd30e6644464cb7b))
* **plugin:** tick enabled plugins on the standalone controller ([#272](https://github.com/wayhouse-proxy/wayhouse/issues/272)) ([8e65215](https://github.com/wayhouse-proxy/wayhouse/commit/8e65215907647d539733bf34838507b8272d8251))
* rolling fleet upgrades with a version-skew view and an upgrading guide ([#261](https://github.com/wayhouse-proxy/wayhouse/issues/261)) ([9aed0e5](https://github.com/wayhouse-proxy/wayhouse/commit/9aed0e52f6da5d20e3c382c7c619485e290e5056))
* sniffer upload keeps the previous module, rollback and automatic fallback ([#184](https://github.com/wayhouse-proxy/wayhouse/issues/184)) ([#244](https://github.com/wayhouse-proxy/wayhouse/issues/244)) ([f4a2a8c](https://github.com/wayhouse-proxy/wayhouse/commit/f4a2a8cff53317db68a4142d675e15c64d2693d2))
* **ui:** browse sniffer registries and install verified sniffers ([#229](https://github.com/wayhouse-proxy/wayhouse/issues/229)) ([8166edb](https://github.com/wayhouse-proxy/wayhouse/commit/8166edb75c58942f3834b055ee6ffa4fcd745745))
* **ui:** install sniffers from a registry on the Sniffers page ([#232](https://github.com/wayhouse-proxy/wayhouse/issues/232)) ([434f709](https://github.com/wayhouse-proxy/wayhouse/commit/434f709dbd2b5fe1dd353b34492729d833d09726))
* **ui:** plugins page to upload, approve, enable and delete plugins ([#275](https://github.com/wayhouse-proxy/wayhouse/issues/275)) ([ab1d7f3](https://github.com/wayhouse-proxy/wayhouse/commit/ab1d7f3a4839e59f312b6f06b7ce6f30a5168b09))
* update and roll back sniffers fleet-wide from the Sniffers page ([#184](https://github.com/wayhouse-proxy/wayhouse/issues/184)) ([#250](https://github.com/wayhouse-proxy/wayhouse/issues/250)) ([ad79529](https://github.com/wayhouse-proxy/wayhouse/commit/ad795293942a7ea114a404d69333f6b20567999a))
* wayhouse-registry crate with index format, verification and generator ([#224](https://github.com/wayhouse-proxy/wayhouse/issues/224)) ([bc41ee9](https://github.com/wayhouse-proxy/wayhouse/commit/bc41ee94ab597f8bec50e77e34491c83bdc64cab))


### Bug Fixes

* a replaced UDP group leaves the SO_REUSEPORT hash while it drains ([#256](https://github.com/wayhouse-proxy/wayhouse/issues/256)) ([9f905d5](https://github.com/wayhouse-proxy/wayhouse/commit/9f905d52fbea46326441b22507289fe6476543c8))
* accepted triage items (registry rules, relay warnings, peer retry, docs) ([#335](https://github.com/wayhouse-proxy/wayhouse/issues/335)) ([376c7ab](https://github.com/wayhouse-proxy/wayhouse/commit/376c7ab84963a89c3f3269963fa6b5fab5a12c29))
* batch of wave 3 follow-ups (sniffer swap cleanup, updates UI, CI timeouts, docs) ([#255](https://github.com/wayhouse-proxy/wayhouse/issues/255)) ([0750216](https://github.com/wayhouse-proxy/wayhouse/commit/075021642bed5eaa72bef58de45e581603b5383f))
* **core:** canonicalise IPv4-mapped peers and bound the rate limiter ([#314](https://github.com/wayhouse-proxy/wayhouse/issues/314)) ([020f746](https://github.com/wayhouse-proxy/wayhouse/commit/020f746f0fff2c42f1c682ca6def260d4d1c325f))
* **core:** fail the sniffer scan when a pinned module fails validation ([#212](https://github.com/wayhouse-proxy/wayhouse/issues/212)) ([426f726](https://github.com/wayhouse-proxy/wayhouse/commit/426f7260b7da67cf5b6366762d890a201ccc600e))
* **core:** gossip health versions survive a restart, add gossip frame magic byte ([#273](https://github.com/wayhouse-proxy/wayhouse/issues/273)) ([4c6c600](https://github.com/wayhouse-proxy/wayhouse/commit/4c6c600a8cb4b992001923f30841b3d4f05f3c48))
* enforce sniffer min_proxy and tidy UDP hand-off and listener reload ([#276](https://github.com/wayhouse-proxy/wayhouse/issues/276)) ([14218b9](https://github.com/wayhouse-proxy/wayhouse/commit/14218b9bf55bcf4894242e8df02cee69ece37f20))
* **ha:** harden forwarded writes, gossip registers, adopt and tunnel registries ([#325](https://github.com/wayhouse-proxy/wayhouse/issues/325)) ([8a5f680](https://github.com/wayhouse-proxy/wayhouse/commit/8a5f68047042543c25ac046ea56ced61ede72309))
* harden HA, gossip and tunnel registries before 0.2.0 ([#318](https://github.com/wayhouse-proxy/wayhouse/issues/318)) ([526c4e8](https://github.com/wayhouse-proxy/wayhouse/commit/526c4e86c18fea58ca2872f9e6d1c8f8679a9ee1))
* **ha:** schema gate and subscribe filter, secret revocation, upload cap exit, key-reuse log ([#345](https://github.com/wayhouse-proxy/wayhouse/issues/345)) ([34ddd5f](https://github.com/wayhouse-proxy/wayhouse/commit/34ddd5f87a6e6721ab884fc47aee3460a3779427))
* **ha:** serialize adoption with direct writes, drop non-member gossip registers ([#327](https://github.com/wayhouse-proxy/wayhouse/issues/327)) ([84b3d00](https://github.com/wayhouse-proxy/wayhouse/commit/84b3d004ceed0993fb0cd04dcf4e5359282cdebc))
* let fleet and UI sniffer uploads carry modules up to the proxy cap ([#228](https://github.com/wayhouse-proxy/wayhouse/issues/228)) ([a8c954c](https://github.com/wayhouse-proxy/wayhouse/commit/a8c954c5fb2ca99b08657433cce0cf21d572a86f))
* **plugins:** bound tick interval, cache webhook-only plugins, batch low-severity hardening ([#316](https://github.com/wayhouse-proxy/wayhouse/issues/316)) ([94754bf](https://github.com/wayhouse-proxy/wayhouse/commit/94754bf29c860d3424c513a3779d6682177e4fa8))
* **plugins:** harden the plugin host, store, HA gates and secret binding ([#328](https://github.com/wayhouse-proxy/wayhouse/issues/328)) ([a916dc3](https://github.com/wayhouse-proxy/wayhouse/commit/a916dc3d0a00e7e27d56ae790a33ea59d6ecf6c4))
* **proxy:** retry a failed config re-fetch after an overlay change ([#333](https://github.com/wayhouse-proxy/wayhouse/issues/333)) ([905d2cd](https://github.com/wayhouse-proxy/wayhouse/commit/905d2cd4a0ccb3baf1b77213bd0bfd89890dec91))
* small hardening batch (registry address guard, accept backoff, promote gate) ([#233](https://github.com/wayhouse-proxy/wayhouse/issues/233)) ([794cf27](https://github.com/wayhouse-proxy/wayhouse/commit/794cf27777bf3c3e1bc8d0c09d217d4e9c2d6e8c))
* **test:** hand out each fleet-test port once (ha_tls flake) ([#350](https://github.com/wayhouse-proxy/wayhouse/issues/350)) ([597ff53](https://github.com/wayhouse-proxy/wayhouse/commit/597ff533eb41c4db04939f5722c2f7b8bf7605c6))
* **test:** robust fleet startup wait and sniffer ticker test under load ([#332](https://github.com/wayhouse-proxy/wayhouse/issues/332)) ([5e77c7c](https://github.com/wayhouse-proxy/wayhouse/commit/5e77c7c3654e344c5e78d3357e84b2921653f868))
* tighten validators before 0.2.0 (plugin bounds, registry limits and URLs, discovery token URLs) ([#349](https://github.com/wayhouse-proxy/wayhouse/issues/349)) ([7e5ee1d](https://github.com/wayhouse-proxy/wayhouse/commit/7e5ee1d39050bf4328c42c1da1d80b40a1a13708))
* UI fonts, proxy Origin check, shared IPv6 allowlist, reload scans sniffers first ([#324](https://github.com/wayhouse-proxy/wayhouse/issues/324)) ([1f1aab6](https://github.com/wayhouse-proxy/wayhouse/commit/1f1aab6add97ced5b1b180dcee541179c9cabd53))
* **ui:** add cross-site guard, encode aggregator paths, bound sniffer stores, batch lows ([#323](https://github.com/wayhouse-proxy/wayhouse/issues/323)) ([178ce88](https://github.com/wayhouse-proxy/wayhouse/commit/178ce8811aaa351c0dcd1a42a49fc2944334df18))
* uniform login throttle, UI/core lows, registry and relay follow-ups ([#346](https://github.com/wayhouse-proxy/wayhouse/issues/346)) ([7ee1719](https://github.com/wayhouse-proxy/wayhouse/commit/7ee1719cc46a344f26c16e0ba8355ebcc74603a7))


### Code Refactoring

* move the bundled sniffers to wayhouse-proxy/sniffers ([#245](https://github.com/wayhouse-proxy/wayhouse/issues/245)) ([2559981](https://github.com/wayhouse-proxy/wayhouse/commit/2559981f6529ed2b5ca3768b06be032b261df8ab))

## [0.1.0](https://github.com/wayhouse-proxy/wayhouse/compare/v0.0.1...v0.1.0) (2026-10-07)


### Features

* plugin ABI version declared in the module and enforced by the host ([#199](https://github.com/wayhouse-proxy/wayhouse/issues/199)) ([8c2b449](https://github.com/wayhouse-proxy/wayhouse/commit/8c2b4499f5dd4990d186386b570b8b7be04a5877))
* protocol, config and store version fields ([#200](https://github.com/wayhouse-proxy/wayhouse/issues/200)) ([397c5da](https://github.com/wayhouse-proxy/wayhouse/commit/397c5da3a320174f3e92504254ed3304caf93efd)), closes [#192](https://github.com/wayhouse-proxy/wayhouse/issues/192)


### Bug Fixes

* **ci:** leave the generated CHANGELOG.md out of the Prettier check ([#188](https://github.com/wayhouse-proxy/wayhouse/issues/188)) ([#206](https://github.com/wayhouse-proxy/wayhouse/issues/206)) ([1728475](https://github.com/wayhouse-proxy/wayhouse/commit/172847519348cb06d7c99e59e98b9ae584670404))
* **ci:** use the real release-please branch name ([#188](https://github.com/wayhouse-proxy/wayhouse/issues/188)) ([#204](https://github.com/wayhouse-proxy/wayhouse/issues/204)) ([236d87c](https://github.com/wayhouse-proxy/wayhouse/commit/236d87cffff048d207187dae6c87022cd93a9746))
