# Changelog

## [0.2.7](https://github.com/perfectra1n/gea/compare/v0.2.6...v0.2.7) (2026-12-19)


### Features

* **cli:** --page N on list commands ([3e98c15](https://github.com/perfectra1n/gea/commit/3e98c153859909c0588369e9b4af482d8e31bc6f))
* **cli:** a global --dry-run that withholds every write a command would make ([29b3ddd](https://github.com/perfectra1n/gea/commit/29b3dddfc1034840f683bd517ed0473407a82d99))
* **cli:** gea help &lt;topic&gt;, gea schema and gea man ([464f56a](https://github.com/perfectra1n/gea/commit/464f56a39eabb8555478c39e787a29dd49ca4f12))
* **cli:** global --dry-run, --csv, --page, --no-input, --cwd, JSON errors, help topics, schema and man pages ([8528044](https://github.com/perfectra1n/gea/commit/85280446355ea9817057b757c7d3c0125d43680d))
* **core:** a dry-run transport and git wrapper that withhold writes ([1adddd2](https://github.com/perfectra1n/gea/commit/1adddd2168604bac41268183e778389c7df2d315))
* **output:** --csv renders the --json fields as CSV ([f07d093](https://github.com/perfectra1n/gea/commit/f07d0939d6a1f407364325a239364d4a47c777b2))


### Bug Fixes

* **api:** write paginated --csv under one header ([ae44259](https://github.com/perfectra1n/gea/commit/ae44259a7956d2181265bb9a2dfac1cdcb2f8dc2))
* **auth:** honour --insecure-skip-tls-verify on every client, not only the runtime's ([bc5181c](https://github.com/perfectra1n/gea/commit/bc5181c4b6265481d1a4d2c04c0d49665a7badf0))
* **auth:** one warning, on one line, when the credential helper cannot renew ([7e5eb51](https://github.com/perfectra1n/gea/commit/7e5eb514120e298c8e4c3d6e61071ee211486e60))
* **cli:** a bare --json under --dry-run asks for the JSON report ([26046b9](https://github.com/perfectra1n/gea/commit/26046b983de2df0ceba105bcae208c2ecaf46022))
* **cli:** a dry-run report that cannot be written fails, and a bad GEA_ERROR_FORMAT hides nothing ([dd35b47](https://github.com/perfectra1n/gea/commit/dd35b47df31018b23c9001755623250e9dae2ff2))
* **cli:** a failed fetch inside a skipped page is an error, not an empty page ([223e81e](https://github.com/perfectra1n/gea/commit/223e81e9f3f18cbc1cc1fd786218aa4d6c9bce52))
* **cli:** a refusal of machine output names the flag that was given ([228676b](https://github.com/perfectra1n/gea/commit/228676b57b6f5997ae84fbcde2abe0ed2e2e52d5))
* **cli:** ask every question through the shared prompting gate ([b676990](https://github.com/perfectra1n/gea/commit/b6769900dffddf17d59ad3d7316fb72d565c3359))
* **cli:** count the whole collection behind a --page, and say when a page is empty ([b277015](https://github.com/perfectra1n/gea/commit/b2770159eb56c1e45f90e1d35840c11d80bdc613))
* **cli:** every GEA_ variable through one lookup that names what it found ([9610b75](https://github.com/perfectra1n/gea/commit/9610b75b43a623c9f187f1824d848d274e4b2c48))
* **cli:** GITEA_INSTANCE_URL and GITEA_SERVER_URL are a last resort, not GITEA_HOST ([c2d4c4c](https://github.com/perfectra1n/gea/commit/c2d4c4cf466cbe9f52f1a011c9c17dd45b2886f2))
* **cli:** keep a repeated form field in the JSON dry-run report ([8d31512](https://github.com/perfectra1n/gea/commit/8d3151251f0cc52f99def0f0402561bcf90fed4c))
* **cli:** name --csv, not --json, when a --csv selection is refused ([ff34479](https://github.com/perfectra1n/gea/commit/ff344793c82609a0ec2d54e877bd2dbbeba7381a))
* **cli:** one credential-free host resolution for the real run and its dry run ([bd27639](https://github.com/perfectra1n/gea/commit/bd2763939723e5996fbc6c4291476d772e6f64f5))
* **cli:** one editor launcher, which an explicit --editor may always open ([d9133ac](https://github.com/perfectra1n/gea/commit/d9133acc73f864f8200ebc38476e59c724f79a10))
* **cli:** one JSON contract for dry runs, and a git-version-aware fetch ([531159f](https://github.com/perfectra1n/gea/commit/531159fa06e2baeaf39236858518a8f815c7bf78))
* **cli:** read a missing secret from a pipe, never from a terminal ([8b219e2](https://github.com/perfectra1n/gea/commit/8b219e28b46daa579503f5833a26eaaa45070ed0))
* **cli:** read a piped password as one line, a piped secret to the end ([6bc0f9e](https://github.com/perfectra1n/gea/commit/6bc0f9e983b48303ff0f3c5d39476c7daf148032))
* **cli:** read GEA_ERROR_FORMAT only for a failure that is printed ([44cd4aa](https://github.com/perfectra1n/gea/commit/44cd4aabcc3025fe6ff12262cc0b9650ed62a78e))
* **cli:** refuse --web under --dry-run only where it opens a browser ([4ea9714](https://github.com/perfectra1n/gea/commit/4ea9714a2b635056c4e019500e4d5e101a777f0d))
* **cli:** resolve a checkout path against --cwd exactly once ([2c51985](https://github.com/perfectra1n/gea/commit/2c51985890ac3862e281e4945ef3c07be158467b))
* **cli:** resolve checkout paths against --cwd ([f24973e](https://github.com/perfectra1n/gea/commit/f24973ebaee2a9766f42a133f366c6c124dfe1be))
* **cli:** say a dry run sent no write, not that it sent nothing ([6309520](https://github.com/perfectra1n/gea/commit/6309520199159d3751ff31391d32e774d6b21d56))
* **cli:** settle round-eight review findings ([65a2a6a](https://github.com/perfectra1n/gea/commit/65a2a6af223acbff87ad3f97ded0825039e58ff3))
* **cli:** settle round-eighteen review findings ([3f7793f](https://github.com/perfectra1n/gea/commit/3f7793f863733a5ba7a44fe74eb4b54a521d1d02))
* **cli:** settle round-eleven review findings ([2d7b317](https://github.com/perfectra1n/gea/commit/2d7b31708278d4af5b815a9e09b8f84fe526ada9))
* **cli:** settle round-fifteen review findings ([0008c8b](https://github.com/perfectra1n/gea/commit/0008c8bfb1915d370e922a2ea4c0a6ce2ed76892))
* **cli:** settle round-fourteen review findings ([34f6978](https://github.com/perfectra1n/gea/commit/34f6978b1aef105a81e5e3c1d211e019a5b358a5))
* **cli:** settle round-seven review findings on dry runs and redaction ([07068f1](https://github.com/perfectra1n/gea/commit/07068f19551e4916c5550172c0d6e55118fbaca2))
* **cli:** settle round-seventeen review findings ([2eea9c1](https://github.com/perfectra1n/gea/commit/2eea9c139706ca4cfb363efb6c56340ce84c4d5b))
* **cli:** settle round-six review findings on the global flags ([45eb991](https://github.com/perfectra1n/gea/commit/45eb991c2f2540ea7dc5f9ca206ccb46b1f0f897))
* **cli:** settle round-sixteen review findings ([1ae7bfc](https://github.com/perfectra1n/gea/commit/1ae7bfc2de9e5bebe8bf660a2b22167cbcedf26a))
* **cli:** settle round-ten review findings ([ce3898c](https://github.com/perfectra1n/gea/commit/ce3898cd3e7626921eb257a84a45e0bd474d20f2))
* **cli:** settle round-thirteen review findings ([fd191d5](https://github.com/perfectra1n/gea/commit/fd191d50838cb547ce43fa9810f09c78b6c15863))
* **cli:** settle round-twelve review findings ([03e9265](https://github.com/perfectra1n/gea/commit/03e9265c65ff55aeb06f12887244cb20e7ca087f))
* **cli:** write drafts and editor buffers through one private-file helper ([6604f0b](https://github.com/perfectra1n/gea/commit/6604f0bdff3afb6d66ba80c7ca2f770401b1b1ed))
* **cli:** write the editor's buffer to a new private file ([726b827](https://github.com/perfectra1n/gea/commit/726b82776a1def2429e542b96d725089c3277285))
* **completion:** complete from the real command tree ([6572b32](https://github.com/perfectra1n/gea/commit/6572b329125c16dc8acaa6c1af7f2fdc934689f4))
* **core:** one redaction rule for every request-body encoding ([9b02fd7](https://github.com/perfectra1n/gea/commit/9b02fd7d7436de78dfe4dc8d605dbc702f909407))
* **core:** remote -v followed by a subcommand is not a read ([b788963](https://github.com/perfectra1n/gea/commit/b788963fd828d8fdcaae6d700d01eb70365d7010))
* **core:** the dry-run git classifier allowlists options per subcommand ([176eba0](https://github.com/perfectra1n/gea/commit/176eba06988219b8f078e6d6acfe01661bf2fbce))
* **git:** pass --insecure-skip-tls-verify to git subprocesses ([3070d62](https://github.com/perfectra1n/gea/commit/3070d6268b0cca111fce012f903377bd477c7264))
* **git:** relax git for the instance's roots, not for collected URLs ([091dd2d](https://github.com/perfectra1n/gea/commit/091dd2d6809d021a235816a2169076ba8f831863))
* **git:** relax TLS for the clone URL's origin too ([63fe220](https://github.com/perfectra1n/gea/commit/63fe220722b26ed27562e26a1a6fc496d7b180f7))
* **git:** scope git's TLS relaxation to the instance and tell the credential helper ([21862d2](https://github.com/perfectra1n/gea/commit/21862d2faaa3b2c34d332d85c814a3cfbf646acf))
* **http:** follow an https upgrade of the instance and explain refused redirects ([455b992](https://github.com/perfectra1n/gea/commit/455b99294796ac7aef53c076cca7f131637273a1))
* **http:** match Policy::limited's hop count and keep https upgrades on their port ([e5ebebc](https://github.com/perfectra1n/gea/commit/e5ebebc019602dd7578243af6ea00c04078df5c8))
* **output:** write a CSV cell a spreadsheet would run as text ([ddac827](https://github.com/perfectra1n/gea/commit/ddac8275741675f6e8fb71a6d78d17ed6e3940b9))
* parity bug fixes (TLS skip flag, manually-merged commit, variable help, webhook auth header) ([f91131d](https://github.com/perfectra1n/gea/commit/f91131df187f554d2c27b0c3b81f9d68323d4ffb))
* **pr:** expand an abbreviated --commit to the full id before a manual merge ([22fccce](https://github.com/perfectra1n/gea/commit/22fccce03e3e499987352ddd0ee4791e1c770ea6))
* **pr:** fetch the head commit before judging a local branch after -d ([a5fab14](https://github.com/perfectra1n/gea/commit/a5fab14596f30912075fbc4630280d2850415373))
* **pr:** keep a manual merge's outcome when -d cannot delete the head ([0c995a4](https://github.com/perfectra1n/gea/commit/0c995a4522a45c1f1ceda2a0de0dee4eb21c365b))
* **pr:** match pr merge -s manually-merged to Gitea's manual path ([f99cabb](https://github.com/perfectra1n/gea/commit/f99cabb8453f9b6fe53461dfe492571f13577b98))
* **pr:** prune only a same-repository head and call only short ids ambiguous ([ef2b32a](https://github.com/perfectra1n/gea/commit/ef2b32a700ae23551c9d490021ea08b02f6d31ca))
* **pr:** refuse -d with manually-merged, always resolve --commit, keep unpushed local branches ([7bd410d](https://github.com/perfectra1n/gea/commit/7bd410d9b781ebd38fdab5bb1b7c6c3658012a0d))
* **pr:** say nothing about a same-named branch outside a clone of the repository ([dd43896](https://github.com/perfectra1n/gea/commit/dd438961d82275383e05aea5a5c2201ab0489558))
* **pr:** send the merge commit for -s manually-merged via --commit ([f91b503](https://github.com/perfectra1n/gea/commit/f91b50372e779f512a5c619825718a2fab5233b6))
* **raw:** describe a dry run from the configuration, without a runtime ([e639b1c](https://github.com/perfectra1n/gea/commit/e639b1c162b9573ff3be4b64ccc0a790d9b5964e))
* **raw:** mask form fields and non-JSON bodies in a dry-run record ([0b79507](https://github.com/perfectra1n/gea/commit/0b79507c40210190255b0f952bb4e9d880295fda))
* **raw:** record a raw dry run like every other dry run ([f307299](https://github.com/perfectra1n/gea/commit/f30729979f3dd709ce0d5205189258ecd4630f02))
* **runtime:** honour --insecure-skip-tls-verify instead of refusing it ([a41e82d](https://github.com/perfectra1n/gea/commit/a41e82db8b868695aee7afde9ed331f5168daf5d))
* **secret:** preview secret set under --dry-run without asking for the value ([c7785e9](https://github.com/perfectra1n/gea/commit/c7785e93bc5fc7c49dfc51d0017ef06dad4b04d2))
* **tls:** refuse cross-host redirects and unvouched helper relaxation ([7318345](https://github.com/perfectra1n/gea/commit/7318345bb05c8a40e3cb93fc2d33c6c723913366))
* **tls:** relax git for exact URLs only and keep the credential helper verifying ([1a56f6e](https://github.com/perfectra1n/gea/commit/1a56f6e172b417c1634cb323fa6d7589fbc98f75))
* **upgrade:** say that upgrade keeps verifying when given --insecure-skip-tls-verify ([6d1637c](https://github.com/perfectra1n/gea/commit/6d1637cc55e9128a75eb8886e6efaf806c9b9f56))
* **variable:** stop calling variables secrets in --org/--user help ([0af9d91](https://github.com/perfectra1n/gea/commit/0af9d91e0b3116abfd8d0d542800f951081f0bb0))
* **webhook:** confirm an empty Authorization header and re-enter a value ([c5208c7](https://github.com/perfectra1n/gea/commit/c5208c704acc6b2e0f8ebd5f54147e07942aeed1))
* **webhook:** fetch the hook before prompting for its Authorization header ([635a93b](https://github.com/perfectra1n/gea/commit/635a93b8782314482b484af6df2dbe9bc10b2c6b))
* **webhook:** require re-sending or clearing the Authorization header on edit ([567aad4](https://github.com/perfectra1n/gea/commit/567aad419bcde55fb9f5286197521f5530f1e015))


### Code Refactoring

* **issue:** ask the shared prompting gate instead of a private copy ([cbcd5f1](https://github.com/perfectra1n/gea/commit/cbcd5f16a4a39d3e454c5774aa83bc5126136cf3))
* **output:** read the terminal environment through the one Env ([6c5422e](https://github.com/perfectra1n/gea/commit/6c5422e24f717702f5f1482f73afbab6372f735b))


### Documentation

* -d with manually-merged is refused; the TLS flag covers clone URLs ([6077e88](https://github.com/perfectra1n/gea/commit/6077e884b0fd95bb1ca10a506f2de636b3680df1))
* describe pr merge -s manually-merged and --insecure-skip-tls-verify ([f78dd79](https://github.com/perfectra1n/gea/commit/f78dd79584ad406b11ae59c12aeef12a55178d86))
* how commands inherit --dry-run, --csv, --page and --no-input ([3dbfcae](https://github.com/perfectra1n/gea/commit/3dbfcaef9a25495f2dc0061a509624b8196f0e58))


### Tests

* **cli:** bring two dry-run case comments up to date ([6f1b13c](https://github.com/perfectra1n/gea/commit/6f1b13c4e40a3cb653b009b65acb9d3ecfb27f58))
* **cli:** dry-run cases for Actions and package commands ([4105732](https://github.com/perfectra1n/gea/commit/41057323716c274429f947b6af0bb95d87485916))
* **cli:** dry-run cases for admin, org, user and the rest ([b2bcd8b](https://github.com/perfectra1n/gea/commit/b2bcd8b6e1031ef67068e0579721b2397b89f6c0))
* **cli:** dry-run cases for issue and pr ([9d3faa7](https://github.com/perfectra1n/gea/commit/9d3faa700118c96c629d443624dcde4a4e586848))
* **cli:** dry-run cases for repository commands ([dd58e0c](https://github.com/perfectra1n/gea/commit/dd58e0c8fc2a2ad9c50941a0c7e5b0b664f7c887))
* **cli:** hold the paths main added to --dry-run ([32b24ad](https://github.com/perfectra1n/gea/commit/32b24ad978b31fb606605ad2c17463ef97decb2e))
* **http:** close each connection in the redirect test server ([9eb5aa7](https://github.com/perfectra1n/gea/commit/9eb5aa774b8d30c861e6a9c9aa1195d637b80258))
* **itest:** drive help, schema, man, --dry-run, --csv, --page and JSON errors live ([92bf460](https://github.com/perfectra1n/gea/commit/92bf4607fb7c14b38d1b39ec0d3fa5082d3f031d))


### Continuous Integration

* **renovate:** fix the preset name, run checks on every update, and keep releases to the shipped binary ([2586040](https://github.com/perfectra1n/gea/commit/2586040665a170739025b101444b37c759a26b5b))
* **renovate:** hold actions back a fortnight, gate release-workflow actions, and fix the test-crate list ([6b4b1a6](https://github.com/perfectra1n/gea/commit/6b4b1a674fa3be2b45e1729f011c6837d3273828))
* **renovate:** keep dependency bumps from cutting breaking or tooling-only releases ([d1f7b04](https://github.com/perfectra1n/gea/commit/d1f7b047be54eb23bfd1bdf423053606db1c1402))
* **renovate:** keep human chores releasable, and name the test-only crates ([cf599b8](https://github.com/perfectra1n/gea/commit/cf599b87b98c31feeb1ae9d308b2a0e0154b8124))
* **renovate:** let the CLI pin update, use the built-in toolchain manager, and type all Cargo updates alike ([65fcc9d](https://github.com/perfectra1n/gea/commit/65fcc9db25f87879dd4b42cf534959236217bdc7))
* **renovate:** name the custom regex manager by its current id ([7134762](https://github.com/perfectra1n/gea/commit/71347621de7f32fb134bbc1e347c8f1592e747a0))
* **renovate:** push with git, pin the CLI image by digest, and state commit types explicitly ([1957ef7](https://github.com/perfectra1n/gea/commit/1957ef730b78bac46c78ef1b682b6317ec9c61e6))
* **renovate:** review every action update by hand, and dist-check dependency changes ([821fd38](https://github.com/perfectra1n/gea/commit/821fd384ec58152956e3bcc7ccbf89e2fbf5c041))
* **renovate:** review lock file maintenance by hand, and commit under a dedicated author ([da02760](https://github.com/perfectra1n/gea/commit/da027602c6e6a0958417b750f3f5de293df6a3c9))
* **renovate:** review policy and runner bumps by hand, and type every update by what it ships ([e5ca67d](https://github.com/perfectra1n/gea/commit/e5ca67d2d51f4dc9923553aec040cbc9beb3563e))
* **renovate:** run Renovate from GitHub Actions on a schedule ([f4ff950](https://github.com/perfectra1n/gea/commit/f4ff95001c26fa2dedebf0affbeb0b231f7fd826))
* **renovate:** run Renovate from GitHub Actions on a schedule ([beff791](https://github.com/perfectra1n/gea/commit/beff791e6460c38e3f77b643a1c8a5e43185b046))
* **renovate:** settle round-eleven review findings ([bdacd0b](https://github.com/perfectra1n/gea/commit/bdacd0bf07fdae108c91ef8406ef725f35895c47))
* **renovate:** settle round-thirteen review findings ([9edbd77](https://github.com/perfectra1n/gea/commit/9edbd7781b7c09b69fb8f894b4ddceffc14c75bb))
* **renovate:** settle round-twelve review findings ([6c464b0](https://github.com/perfectra1n/gea/commit/6c464b045e1bf939876bf7316f59416c4c3b21a3))
* **renovate:** wait three days on crates, and show release-only action bumps ([aa5108f](https://github.com/perfectra1n/gea/commit/aa5108f8868c757afb17836c3346daf928e7a572))

## [0.2.6](https://github.com/perfectra1n/gea/compare/v0.2.5...v0.2.6) (2026-12-12)


### Features

* add gea upgrade to update the installed binary ([fdea209](https://github.com/perfectra1n/gea/commit/fdea209fb442f4bd2674b5af1e873493803d0fa4))
* **core:** add self-update outcomes to the error taxonomy ([0a737a3](https://github.com/perfectra1n/gea/commit/0a737a347bd13a533bf178195d3198cfd2737c3a))
* **upgrade:** add gea upgrade to replace the binary with a release ([6a1aa11](https://github.com/perfectra1n/gea/commit/6a1aa117887b4db0ffc6e30489ce111b78b4648f))


### Continuous Integration

* **release:** publish a bare binary per target for gea upgrade ([2fddb31](https://github.com/perfectra1n/gea/commit/2fddb31c4bdc9a39e0256ec5ce79b9344c4103ae))

## [0.2.5](https://github.com/perfectra1n/gea/compare/v0.2.4...v0.2.5) (2026-12-12)


### Features

* develop gea in this repository again ([be77f97](https://github.com/perfectra1n/gea/commit/be77f97faa4e4989bbe1f40e97bcc75080cce1e6))


### Bug Fixes

* **deps:** update serde, serde_json and pin-project-lite ([30bfd45](https://github.com/perfectra1n/gea/commit/30bfd45f0866362a2e69aac3be43117d337406cf))
* **install:** install from this repository's releases again ([ed904b5](https://github.com/perfectra1n/gea/commit/ed904b588e33985658911f40b11e8a8563114853))


### Documentation

* gea is developed in this repository again ([b68461a](https://github.com/perfectra1n/gea/commit/b68461ad77218957906d4b017282953614ac4871))


### Continuous Integration

* **dist-check:** test install.sh against real releases ([88f62b8](https://github.com/perfectra1n/gea/commit/88f62b8c14084792f07ef511cf437416ec4b9f1d))
* **release:** start the next release at 0.2.4 ([4337f19](https://github.com/perfectra1n/gea/commit/4337f190bb453cf78f090d00beebb4653440f125))
* update mise-action to v5.3.0 ([cc48247](https://github.com/perfectra1n/gea/commit/cc48247c4007a15b0f5d2f18b7988c5cae0ca173))
* use one mise-action version in every workflow ([ba25353](https://github.com/perfectra1n/gea/commit/ba253537ee0c9d9033df1eb7282ae7fa9f7edbe6))

## [0.2.4](https://github.com/perfectra1n/fjo/compare/gea-v0.2.3...gea-v0.2.4) (2026-11-29)

Released from the [fjo repository](https://github.com/perfectra1n/fjo/releases/tag/gea-v0.2.4) as `gea-v0.2.4`, while gea was developed there.


### Features

* **spec:** update Gitea API spec to v28.4.0 ([a4dca9e](https://github.com/perfectra1n/fjo/commit/a4dca9ea6df1de9d97881a023a32637068b5d2a6))
* **spec:** update Gitea API spec to v28.4.0 ([dac0125](https://github.com/perfectra1n/fjo/commit/dac012546076d81eca62af42a21df16dac100862))


### Bug Fixes

* **cli:** name the running tool in the missing-comment hint ([fc572e3](https://github.com/perfectra1n/fjo/commit/fc572e30cdc26fa0ecf183e810d20c9fe00b11ef))
* **ratchets:** keep shared code in view after a forge-gated parameter ([2904f13](https://github.com/perfectra1n/fjo/commit/2904f139afe8bc81fced2f5277d40c7788c3eb5b))
* **release:** stop one tool's release from releasing the other ([31c0ac4](https://github.com/perfectra1n/fjo/commit/31c0ac4582232cef64f391c7d829b078b7d36615))


### Code Refactoring

* build fjo and gea from one Cargo workspace ([c440f6d](https://github.com/perfectra1n/fjo/commit/c440f6d60c2d87ae055e7a00655a1656eaf45bc5))
* build fjo and gea from one shared source tree ([6cc89a2](https://github.com/perfectra1n/fjo/commit/6cc89a21869a4c6f9ee2b4bf46e279c7a5c9288d))
* **cli,xtask:** build fjo and gea from one source tree ([7231c69](https://github.com/perfectra1n/fjo/commit/7231c69f428ba0f52cac1794a6a3b7372ee63650))
* **cli:** build the ci commands for both forges from one source ([37ebc46](https://github.com/perfectra1n/fjo/commit/37ebc46d504e65a69b5b9ee77944956759dcf264))
* **cli:** build the pr and issue commands for both forges from one source ([db88b49](https://github.com/perfectra1n/fjo/commit/db88b4955fd4f94a86cae95be3f40904b5820f09))
* **cli:** share cmd modules nodeinfo through workflow between fjo and gea ([0c36927](https://github.com/perfectra1n/fjo/commit/0c3692713e1432825da1def6f1245f001d493988))
* **cli:** share the a-m command modules between fjo and gea ([8209d8a](https://github.com/perfectra1n/fjo/commit/8209d8a8b0566b393a0d821ae1fb77e4550751d6))
* **cli:** share the admin and support command sources between fjo and gea ([76a0320](https://github.com/perfectra1n/fjo/commit/76a0320b86ab1f6c91e82de1c479ac61d6812f04))
* **cli:** share the auth, times, wiki and workflow command sources between fjo and gea ([d58d9d7](https://github.com/perfectra1n/fjo/commit/d58d9d7a819fc50ca4e928e272a1de19b5b31896))
* **cli:** share the entry point, api, output and integration tests between fjo and gea ([1eb6123](https://github.com/perfectra1n/fjo/commit/1eb6123ee645142f11e425c1eecc2072ac6c301b))
* **cli:** share the repo, project and quota command sources between fjo and gea ([e0dcc61](https://github.com/perfectra1n/fjo/commit/e0dcc617f9abf2f8d9028bff73a03748999f127f))
* **core:** compile forge-core and forge-raw once per forge from one source ([e5f5a6f](https://github.com/perfectra1n/fjo/commit/e5f5a6f331b82cc07f2243ab03cf20b0384664cf))
* **itest:** build fjo-itest and gea-itest from one source tree ([3843583](https://github.com/perfectra1n/fjo/commit/3843583987d6704b1bf9c29f5d6f39eb16383b54))
* **itest:** converge the Forgejo and Gitea integration suites into one source ([895359a](https://github.com/perfectra1n/fjo/commit/895359a69bd3239db08d453c173e592385c373dd))
* **spec:** keep what a spec bump edits in per-forge files ([288b651](https://github.com/perfectra1n/fjo/commit/288b651a6d35966c56e044246005c139f84c66c6))
* **xtask:** one generator source for both forges ([21be096](https://github.com/perfectra1n/fjo/commit/21be096d972acc4d639af3e1ac9e77873c79822f))


### Documentation

* correct paths, versions and coverage numbers left stale ([3dafbe3](https://github.com/perfectra1n/fjo/commit/3dafbe31eec7761a12dbe64008627a43ff70e245))
* describe the single source tree both tools are built from ([7252da1](https://github.com/perfectra1n/fjo/commit/7252da17414de653360f58ac1b6dea895ca3b88d))
* name the vendored spec versions; drop a duplicated crate keyword ([bdad7c5](https://github.com/perfectra1n/fjo/commit/bdad7c550ace1eaaafad4286585948c7d5ffd801))
* **spec:** point the live-coverage lists at the moved generator and harness ([2c8ce8f](https://github.com/perfectra1n/fjo/commit/2c8ce8f234e04eed106924cc231d6a56a1e7bfbe))


### Miscellaneous Chores

* **codegen:** regenerate headers for the moved spec and generator ([10a8227](https://github.com/perfectra1n/fjo/commit/10a8227d08d19c9884db6a7513974c246b921cb2))
* **gea:** verify loader counts against Gitea v28.4.0 ([5b6dd31](https://github.com/perfectra1n/fjo/commit/5b6dd315204e2c2096bbc3b1bd61d84b161731ea))

## [0.2.3](https://github.com/perfectra1n/fjo/compare/gea-v0.2.2...gea-v0.2.3) (2026-11-27)

Released from the [fjo repository](https://github.com/perfectra1n/fjo/releases/tag/gea-v0.2.3) as `gea-v0.2.3`, while gea was developed there.


### Bug Fixes

* **gea:** install from the fjo repository, falling back to the old one for &lt;= v0.2.2 ([6ce0ee4](https://github.com/perfectra1n/fjo/commit/6ce0ee42e03dea13869857e74461010bb3db3bfa))
* **gea:** never fall back to an old version when the release listing fails ([5d9c745](https://github.com/perfectra1n/fjo/commit/5d9c745b7abf3ce4699d91ab229e26b5d3538e8f))
* **gea:** update url to 2.5.9 (RUSTSEC-2026-0592) ([dfd5e45](https://github.com/perfectra1n/fjo/commit/dfd5e45730325e5f8616209a7b8722aeab2897a8))


### Documentation

* document gea's new home ([2c22bff](https://github.com/perfectra1n/fjo/commit/2c22bff8108a1177a8cba3a8432343752f30d431))


### Continuous Integration

* **release:** manage fjo and gea as separate release-please components ([b58dfe0](https://github.com/perfectra1n/fjo/commit/b58dfe084e25f62785841891238ea2b610d2272a))
* run gea's pipelines from the fjo repository, scoped to gea/** ([6049b30](https://github.com/perfectra1n/fjo/commit/6049b301dd8c95a249184900ace4f54f4deaed4e))


### Miscellaneous Chores

* drop gea's per-repo CI and release config (root owns them) ([c3a57bc](https://github.com/perfectra1n/fjo/commit/c3a57bcd8d40fa7510a11e1ffce3774db0f5c283))
* import gea (Gitea CLI) into this repository as a nested workspace ([570a7fa](https://github.com/perfectra1n/fjo/commit/570a7fa1ed95dd423bdabc52ef6fe99f9a36b0ca))
* import gea (Gitea CLI) with full history into gea/ ([009d684](https://github.com/perfectra1n/fjo/commit/009d684f3142c681b11587cf5c44d9c30219e94e))

## [0.2.2](https://github.com/perfectra1n/gea/compare/v0.2.1...v0.2.2) (2026-11-10)


### Bug Fixes

* **codegen:** generate untyped properties as free-form JSON ([91469e1](https://github.com/perfectra1n/gea/commit/91469e126509ab8e47cd08a00597e8031b89ed17))


### Tests

* **itest:** compare the server version with the pinned image ([23eaced](https://github.com/perfectra1n/gea/commit/23eaced662592fd83e07a10df4adff24096f5d35))

## [0.2.1](https://github.com/perfectra1n/gea/compare/v0.2.0...v0.2.1) (2026-11-09)


### Features

* **pr:** inline review threads, replies, resolution and line comments ([43571d7](https://github.com/perfectra1n/gea/commit/43571d78e5b8bb54df49bffe8541b1a0a690ba47))
* **pr:** inline review threads, replies, resolution and line comments ([869cb7d](https://github.com/perfectra1n/gea/commit/869cb7d347518a6884d0b0ba3ee0b10c1a0886fc))
* **spec:** update Gitea API spec to v28.2.0 ([aeabbbf](https://github.com/perfectra1n/gea/commit/aeabbbf1567c4a1a5b899e44a51b72e43396babd))
* **spec:** update Gitea API spec to v28.3.0 ([b7e532a](https://github.com/perfectra1n/gea/commit/b7e532a7a5e1435f83eff5df60cae7edb238b131))


### Bug Fixes

* **deps:** clear this week's cargo-deny findings ([7330224](https://github.com/perfectra1n/gea/commit/7330224d0495ee2e64d2a2da68ae0bb6bb68ef79))
* **deps:** clear this week's RustSec advisories ([7667a96](https://github.com/perfectra1n/gea/commit/7667a964c733c5b36d5e63c31f3945e80673d0cd))


### Code Refactoring

* **pr:** take the pull request as the positional on reply, resolve and unresolve ([b2e7c4e](https://github.com/perfectra1n/gea/commit/b2e7c4e2814b6125c068f6798b2816b9a17a8630))


### Miscellaneous Chores

* **spec:** verify the loader counts against Gitea v28.3.0 ([85c0284](https://github.com/perfectra1n/gea/commit/85c0284e8bd0e6e2b195aafc1ee24ac88ffdaa0b))

## [0.2.0](https://github.com/perfectra1n/gea/compare/v0.1.2...v0.2.0) (2026-10-12)


### ⚠ BREAKING CHANGES

* **spec:** gitea-model drops the NodeInfo* types, which Gitea 28 removed; `ValueTy` gains a variant; gea now speaks the Gitea 28 API.

### Features

* **project:** drive boards through Gitea 28's REST projects API ([df7fe28](https://github.com/perfectra1n/gea/commit/df7fe2842318e721ae1e6798bd9e3f84f4f533ce))
* **project:** drive boards through Gitea 28's REST projects API ([15f8f60](https://github.com/perfectra1n/gea/commit/15f8f606965d139d1e9bc8ff3ea304acdf0df1a1))
* **spec:** target Gitea 28.1.0 ([fc1c4cb](https://github.com/perfectra1n/gea/commit/fc1c4cbf95c770c7dddbdf7233578f208d70bb6e))


### Bug Fixes

* **release:** make --version report the release version ([b05ce10](https://github.com/perfectra1n/gea/commit/b05ce101d6eb32c835b1023cfd643e70ba7f0cea))
* **release:** make --version report the release version ([03131db](https://github.com/perfectra1n/gea/commit/03131db3e4a6e94475934c501e253b77d1d49e30))


### Tests

* **itest:** run the avatar test as an account of its own ([3607d04](https://github.com/perfectra1n/gea/commit/3607d04a3ed6fb92747f6b41d56e3f599df0b13a))
* **itest:** run the avatar test as an account of its own ([392ea0d](https://github.com/perfectra1n/gea/commit/392ea0d6014d248b9451123efcde8dc85f1f9b25))

## [0.1.2](https://github.com/perfectra1n/gea/compare/v0.1.1...v0.1.2) (2026-10-10)


### Features

* **ci:** core run/job/target resolution, CiFailed/CiPending, and a real runner for live tests ([61de034](https://github.com/perfectra1n/gea/commit/61de034adad226c9396298becc8c6b4a07cc9a07))
* **ci:** gea ci group, run/job refs across gea run, pr checks summary + next hints ([ba40b50](https://github.com/perfectra1n/gea/commit/ba40b505f14766ffad4cf2c978cc45c1a8770b53))


### Bug Fixes

* **ci:** address code review on the CI porcelain ([b5532bc](https://github.com/perfectra1n/gea/commit/b5532bcdae9ed0b79749b2189a9ae9ef136a5a4d))
* **pr:** anchor `pr create --fill` to the server's base commit ([40d7de8](https://github.com/perfectra1n/gea/commit/40d7de893331e95bda5a9ad8645395cb802b8e3e))
* **pr:** anchor `pr create --fill` to the server's base commit ([ebc4a96](https://github.com/perfectra1n/gea/commit/ebc4a96d39c56e3177ac282953a38d3fbdd9e16d)), closes [#2](https://github.com/perfectra1n/gea/issues/2)
* **xtask:** read Gitea 28's relocated swagger spec ([44ec066](https://github.com/perfectra1n/gea/commit/44ec066ef9264d6dda5d4c353f1e09fd2430e371))
* **xtask:** read Gitea 28's relocated swagger spec (spec-drift 404) ([afa6bf4](https://github.com/perfectra1n/gea/commit/afa6bf461a60faaeb8ae88680306377b82326cb6))


### Documentation

* **spec:** CI porcelain design — gea ci, flexible run/job refs, pr checks hints ([66b7182](https://github.com/perfectra1n/gea/commit/66b71829542aaa320e1b2bbdb2dba4196ea67079))


### Tests

* **ci:** live end-to-end gea ci/run/pr checks tests against a real runner ([5de31f2](https://github.com/perfectra1n/gea/commit/5de31f2d3df7c19373fcee78dad6386f33438fef))


### Continuous Integration

* **budget:** check the release profile directly and size the budget for step changes ([166b888](https://github.com/perfectra1n/gea/commit/166b888d33bddd19b2f73992b4810160def83426))


### Miscellaneous Chores

* **deps:** bump yanked yoke-derive 0.8.3 to 0.8.4 ([e2a679e](https://github.com/perfectra1n/gea/commit/e2a679eec32f2e1c23c316c7e846ae38cc541716))

## [0.1.1](https://github.com/perfectra1n/gea/compare/v0.1.0...v0.1.1) (2026-09-24)


### Features

* port fjo to Gitea 1.27.3 as gea ([3409f3e](https://github.com/perfectra1n/gea/commit/3409f3e5f5d563ef6819885acf8efa21328dd1a5))

## Changelog
