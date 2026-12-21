# Changelog

## [0.3.0](https://github.com/perfectra1n/gea/compare/v0.2.6...v0.3.0) (2026-12-21)


### ⚠ BREAKING CHANGES

* **alias:** gea alias set no longer replaces an existing alias silently; pass --clobber

### Features

* **activity:** add gea activity and gea repo activity with one shared renderer ([529a730](https://github.com/perfectra1n/gea/commit/529a730da14042ec0368b01da30de4cc453afcd0))
* **alias:** delete several aliases or --all ([c9babd3](https://github.com/perfectra1n/gea/commit/c9babd395f8ef0134b65fe1a3fd398b3ef667294))
* **alias:** refuse to replace an alias without --clobber ([b66a96e](https://github.com/perfectra1n/gea/commit/b66a96e901fdd88a51fe96ededff1f0f4c550199))
* **auth:** log in with --ssh-key or --ssh-agent-key ([225cfde](https://github.com/perfectra1n/gea/commit/225cfdec801dc410830199e79a547fdf7d6244c1))
* **browse:** open commits, branches, activity, labels, milestones, projects and a commit by SHA ([981b0ac](https://github.com/perfectra1n/gea/commit/981b0ac1b11c0569e8dfbf7c0ecce34c9bdddab5))
* **cli:** download -p reads classes and braces, as every glob in gea does ([2faae84](https://github.com/perfectra1n/gea/commit/2faae848cb630663b91f26af9b7d74e378070155))
* **cli:** name the globals a command line gea runs for you takes over ([c6051a7](https://github.com/perfectra1n/gea/commit/c6051a70a9220e40a7f0a12c596e85efcc1d4477))
* **commit:** resolve any revision to a whole commit id for filters ([31a2d17](https://github.com/perfectra1n/gea/commit/31a2d171e6040614361eb3554042926e59df4848))
* **completion:** complete the new pr commands' arguments ([3c7bfed](https://github.com/perfectra1n/gea/commit/3c7bfed8698cf18dad581a96537e9f3e8922889c))
* **completion:** completion scripts that call back into gea, with values from the instance ([e83e7ef](https://github.com/perfectra1n/gea/commit/e83e7ef42df0d0904204b86ba04b78d664665fb1))
* **config:** an api_completion preference for instance lookups while completing ([cc0cedb](https://github.com/perfectra1n/gea/commit/cc0cedbe004bf498a57c8227f86d92af9eca3bea))
* **config:** config path and get --show-source ([a09fb35](https://github.com/perfectra1n/gea/commit/a09fb358c2832b8dfbc519da4e42200984c98a55))
* **config:** git_protocol for clone, fork and create ([7ea098e](https://github.com/perfectra1n/gea/commit/7ea098ed64699382a5773270e02ea56954de419b))
* **context:** resolve SSH-alias remotes with ssh_host ([c3dd3d2](https://github.com/perfectra1n/gea/commit/c3dd3d21dc1efb804ee1ff2032dc8eabd9aa939c))
* **core:** sign API requests with an SSH key or through ssh-agent ([7af9d91](https://github.com/perfectra1n/gea/commit/7af9d918b57fd02e8a205ed65b235937210f42d7))
* **doctor:** check the setup a command here would use, and name what fixes it ([501daed](https://github.com/perfectra1n/gea/commit/501daedf3ada134746c60fe401e8387792879205))
* **error:** a run of another commit than the one expected exits 1 ([c93c046](https://github.com/perfectra1n/gea/commit/c93c046bd75b018ce0c3e60100edd3546a594b3a))
* gea doctor, and shell completion with values from your instance ([a2ea81d](https://github.com/perfectra1n/gea/commit/a2ea81dbd1600078881a1cc7ae8ff9ce7d93fc8d))
* **issue:** --deadline and --ref on issue and pr create and edit ([55a1582](https://github.com/perfectra1n/gea/commit/55a15827eeb9472ab672eb2cac52649f95fad1c9))
* **issue,pr,milestone:** several targets, lock, timeline, due dates, boards, dependencies, comment edit and attachments ([a6e5e05](https://github.com/perfectra1n/gea/commit/a6e5e0531b6c791603284d2983ab53d33fb90aa9))
* **issue:** close, reopen and delete several issues at once ([4b57750](https://github.com/perfectra1n/gea/commit/4b577508d1df2b6155302efdaf3d22c8bd53cc8f))
* **issue:** list filters for mentions, update time, unassigned and kind ([545cce0](https://github.com/perfectra1n/gea/commit/545cce0df2a83d48a078a5218e11041706f8c0aa))
* **issue:** lock and unlock issues ([cb2c36e](https://github.com/perfectra1n/gea/commit/cb2c36e74bec4cdf1e665f043e43b015c1bb5447))
* **issue:** manage attachments on issues, pull requests and comments ([54e8256](https://github.com/perfectra1n/gea/commit/54e825632e069aae31d0b8ae032805d3f56919d1))
* **issue:** one comment flow for issues and pull requests, with edit and delete by id or your last ([3dee66d](https://github.com/perfectra1n/gea/commit/3dee66d85b2e8373ad7bfecf3e3a34e32a4bd182))
* **issue:** put issues and pull requests on project boards from create and edit ([72cef49](https://github.com/perfectra1n/gea/commit/72cef49e78cffd1861a9af332a85cbf66ceed523))
* **issue:** set dependencies from create and edit ([053ead7](https://github.com/perfectra1n/gea/commit/053ead74ffc1404792d05765efe281cbac037b3b))
* **issue:** show an issue's timeline ([950bd9e](https://github.com/perfectra1n/gea/commit/950bd9e87c83afa713195ad12558bb6989940f6d))
* **milestone:** view a milestone, add or remove issues in bulk, and create closed, from a file or over an existing title ([9344d90](https://github.com/perfectra1n/gea/commit/9344d90e5a73eb0baab28a4b9c41f860991865e4))
* **page:** walk Actions lists at a fixed page size, filtering on the client ([4e5959a](https://github.com/perfectra1n/gea/commit/4e5959a599a037ff5e08f6b8fcf2c5d160d1b852))
* per-host connection settings, token minting and SSH-key login, setup-git and config additions ([2a3a2ec](https://github.com/perfectra1n/gea/commit/2a3a2ecf464e19e55b2da90f251715365b7a7702))
* **pr:** add --admin, --match-head-commit, --disable-auto and body flags to pr merge ([4663a01](https://github.com/perfectra1n/gea/commit/4663a013f73972c21e60ff3626bdb2b4e6522387))
* **pr:** add --fill-verbose and maintainer-edit switches ([5cc4d15](https://github.com/perfectra1n/gea/commit/5cc4d158f929d2ed5c47b548186160e66181ca96))
* **pr:** add gea pr backport ([d49b728](https://github.com/perfectra1n/gea/commit/d49b728e4782f8755d3a8ebcbe93c616fd615c55))
* **pr:** add gea pr clean ([c0d1a29](https://github.com/perfectra1n/gea/commit/c0d1a295a96a73dc69ae7aced5241a04f219789a))
* **pr:** add gea pr update-branch ([dbabe9a](https://github.com/perfectra1n/gea/commit/dbabe9a7d1280a2562a351750590a5c9efb5a9c1))
* **pr:** close and reopen several pull requests at once ([ea5b321](https://github.com/perfectra1n/gea/commit/ea5b32126bcc6c6f9e908a15d1b849c5d659ba9f))
* **pr:** filter pr diff and commit diff by path and summarise them ([9ad3f31](https://github.com/perfectra1n/gea/commit/9ad3f315cd29cfb5bfe4433a8a417ef193500f3a))
* **pr:** filter pr list by milestone, draft and missing assignee, and sort it ([e84bdb6](https://github.com/perfectra1n/gea/commit/e84bdb6b83aaa31a8a0d736e9fad40fe37e157d2))
* **pr:** list local branches with their pull requests and checks ([b1a5b91](https://github.com/perfectra1n/gea/commit/b1a5b91e04941bc843cd82557a5538706cf7f917))
* **pr:** lock, unlock and show the timeline of a pull request ([21b88d0](https://github.com/perfectra1n/gea/commit/21b88d05bf09f204d52556d2d50a6fd35441ac8a))
* **pr:** pending reviews, the review lifecycle, and reviewing on the diff in your editor ([b214c06](https://github.com/perfectra1n/gea/commit/b214c06d9ccc5f6f128f7a647fc2ff47ce41d75a))
* **pr:** pin, unpin and delete pull requests ([ecb6d43](https://github.com/perfectra1n/gea/commit/ecb6d43460b3d9e28a47482b1effbce5d8fbd383))
* **pr:** pull request verbs, review lifecycle and gh flag parity ([f552d8a](https://github.com/perfectra1n/gea/commit/f552d8a3a77d92fbced6f9b6ccbed0f4da9efd3d))
* **pr:** request and withdraw reviews from users and teams ([2b0c09c](https://github.com/perfectra1n/gea/commit/2b0c09cee901544b9b2aefaef66f5edd3d56ee2e))
* **pr:** watch pull request checks and limit them to the required ones ([8e33af5](https://github.com/perfectra1n/gea/commit/8e33af5ed9ac7198d9b5c6719b22aab2d25cf536))
* **repo:** --select on repo list, with a shared picker for every list ([c72a17e](https://github.com/perfectra1n/gea/commit/c72a17edd8d88e7a531f1b40f9dc1497c2c16e31))
* **repo:** add repo migrate, reading source credentials from files, stdin or a prompt ([47ae697](https://github.com/perfectra1n/gea/commit/47ae69790de23ebbf7b637c6ab768b4e7d81a9cc))
* **repo:** filter repo list by kind, internal, language, starred and watched ([a16cc47](https://github.com/perfectra1n/gea/commit/a16cc4756c7befff9acecca7834c3b3a89c66add))
* **repo:** label sets, team access, --as-template and template copy switches on repo create ([42f09e1](https://github.com/perfectra1n/gea/commit/42f09e1e6d42ea1bdd095824c9680e2c6fe4abc3))
* **repo:** list and view the licence, gitignore and label-set templates ([020dca8](https://github.com/perfectra1n/gea/commit/020dca88680ad2f4ba2e2f1573748c5018cf8585))
* **repo:** repo migrate, templates, activity feeds, and wider repo create/edit/list and browse ([adda3e5](https://github.com/perfectra1n/gea/commit/adda3e56444d9f5fd6be22868f1bfac7d43df3f4))
* **repo:** toggle projects, merge styles and manual-merge detection in repo edit ([6578f59](https://github.com/perfectra1n/gea/commit/6578f5972dfb1cdbb58728e302d14ed82759146b))
* **run,runner,workflow:** run cancel and download, log following, a scoped runner group, and dotenv secrets ([439a4e1](https://github.com/perfectra1n/gea/commit/439a4e12bba3595764b6521f092ffe723bfb13ae))
* **run:** add run download for artifacts and the log archive ([96f7d8b](https://github.com/perfectra1n/gea/commit/96f7d8bda28d4d97ff2d3f457fb8b84f9c2f7b27))
* **runner:** add a scoped gea runner group, with run runners and admin runner printing through it ([918e59d](https://github.com/perfectra1n/gea/commit/918e59d4c10af04bab54fc01cb235df2a7af70e5))
* **run:** run cancel, pick a run, follow and shape logs, watch with a timeout ([f3c4978](https://github.com/perfectra1n/gea/commit/f3c4978ab841c4aa16918625a2da091720b53cd0))
* **run:** run list takes a commit revision, several statuses, and a time window ([d7dd54e](https://github.com/perfectra1n/gea/commit/d7dd54e7f72435d99873d69e85be22822e0258ea))
* **search:** --public and --visibility on search repos, as on repo list ([cb4e1c1](https://github.com/perfectra1n/gea/commit/cb4e1c12e0b600f6f848560707d2e0cf6521fe39))
* **secret:** secret and variable set take --description and --env-file, and add variable view ([17644b7](https://github.com/perfectra1n/gea/commit/17644b74f14b5d9cae94191c8c200e8eba22e972))
* **wiki,repo:** wiki view --web and repo clone --no-upstream ([830ecea](https://github.com/perfectra1n/gea/commit/830eceab3c9367a9cb7a82fbd5a63053309cfe69))
* **workflow:** name a workflow by its display name as well as its file ([dd7b58b](https://github.com/perfectra1n/gea/commit/dd7b58b3b0c77cef9b633e9d9b7de0b509d3d7a0))
* **workflow:** workflow run --follow, prompts for missing inputs, refuse disabled workflows, and view --web with recent runs ([ee0598e](https://github.com/perfectra1n/gea/commit/ee0598e844ccdc0f058b31b40b330fe514978a24))


### Bug Fixes

* **activity,repo:** refuse what needs to know an owner's kind when the server will not say ([1134daa](https://github.com/perfectra1n/gea/commit/1134daa5f9570aea8151d15303b6041354d3d0de))
* **alias:** delete a name given twice once ([ef4c67f](https://github.com/perfectra1n/gea/commit/ef4c67f301a1bc876052647a096b9fb7086a684a))
* **args:** one credential-name list for masking and refusing, and name only a real scheme ([a3d39fa](https://github.com/perfectra1n/gea/commit/a3d39fadfc8fc590652c3931e7bb038d5fd49751))
* **args:** read a clone address with the URL standard, and refuse one another parser could read differently ([ccb66e2](https://github.com/perfectra1n/gea/commit/ccb66e211968da700ab586c6c1efc907d998b9d4))
* **args:** read a clone address's credentials from its authority only ([6333782](https://github.com/perfectra1n/gea/commit/63337824b77e0fc0418f372d57cead25a0d28a1d))
* **args:** refuse every unencoded @ in an import address, and warn on any in a mirror's ([c863e37](https://github.com/perfectra1n/gea/commit/c863e37e3f729a6434def46ee115a99c8990d5ec))
* **auth:** a --login in another case is said to be saved as the account spells it ([5603c0a](https://github.com/perfectra1n/gea/commit/5603c0a68abeaf06ffad40a416f4d85ef3bcfcc9))
* **auth:** an ignored --login names a token or a key as the way in ([456ad02](https://github.com/perfectra1n/gea/commit/456ad027d4db1f2fd34b2067cba1ee48e047b465))
* **auth:** ask for the two-factor code when Gitea says a missing one is invalid ([5bc7751](https://github.com/perfectra1n/gea/commit/5bc775141326cf33eda408e2f3cd85e5e3b73750))
* **auth:** clear TLS settings setup-git wrote that the host no longer has ([e81a0bd](https://github.com/perfectra1n/gea/commit/e81a0bde09efc60954201e2d2b453d096f5effeb))
* **auth:** mint a --create-token token at the account's login, not the name signed in with ([4b2fa57](https://github.com/perfectra1n/gea/commit/4b2fa57d39de96f9365b917b1cfcb992796106c2))
* **auth:** name an SSH-key login's follow-up commands through the shared builder ([6d20499](https://github.com/perfectra1n/gea/commit/6d204991f26de72f9fcc43e76bb44acc47a8a066))
* **auth:** name minting's and setup-git's follow-up commands through the shared builder ([79cf150](https://github.com/perfectra1n/gea/commit/79cf150e80100fbb6a45da0849c860f0be8a1790))
* **auth:** offer ssh-agent or a key file to an SSH-key login's ignored --login ([e761bec](https://github.com/perfectra1n/gea/commit/e761bec4fc27245d42d4475b6f19c1153a2dd632))
* **auth:** quote setup-git's helper path for anything a shell acts on ([448e61b](https://github.com/perfectra1n/gea/commit/448e61b71bba5ea8bd34e1db8914db5d9d76ba12))
* **auth:** quote user-named values in printed commands as operands and flag values ([dbf4455](https://github.com/perfectra1n/gea/commit/dbf445533f097dbba77a3b09f41ae5e0d77cadd4))
* **auth:** report a wrong password on the password client as that, not a rejected token ([802d6e8](https://github.com/perfectra1n/gea/commit/802d6e87dc98d77812a9a7e353f40689c3b47f70))
* **auth:** say a login's --client-cert cleared the old client_key, and keep it for the same certificate ([3c30e1a](https://github.com/perfectra1n/gea/commit/3c30e1aa4a8c2601796e10aa40b677d5fa8074d9))
* **auth:** say how a minted token's login is saved when --login named it by email ([e6ca492](https://github.com/perfectra1n/gea/commit/e6ca492beb26d9de4e2b77a71aa63897cde6b796))
* **auth:** say when --login is ignored for an SSH-key login ([d9d3dac](https://github.com/perfectra1n/gea/commit/d9d3dac8ace07c637c33b53cd3b48174831835e7))
* **auth:** setup-git --keep-helpers also removes a gea helper from another path ([8c694fd](https://github.com/perfectra1n/gea/commit/8c694fd80ea41cc9ff8755b88540fa4ade7aa405))
* **auth:** setup-git clears only TLS settings whose file is gone ([b107568](https://github.com/perfectra1n/gea/commit/b107568a6b618f2f251499ff5653886b3b613ad7))
* **auth:** setup-git says which TLS settings it left, and finds a gea helper behind a quote ([8198dd6](https://github.com/perfectra1n/gea/commit/8198dd6e9852c7112f7db0014d8958a56920021d))
* **auth:** skip a host in setup-git by the login the helper answers with ([12dd061](https://github.com/perfectra1n/gea/commit/12dd06154a3746f5d3f190388d5d079b1f65fb57))
* **auth:** tell a password refusal apart at the account lookup, and note a prompted email ([daf2cd9](https://github.com/perfectra1n/gea/commit/daf2cd9529e38549d9f95c34951beb71a67e5da6))
* **browse:** tell a repository the server will not show from a missing branch ([3d2484a](https://github.com/perfectra1n/gea/commit/3d2484a699dfaac9abbc427f4eea2a48798a640c))
* **checks:** --required stays pending when every required pattern is one Gitea cannot read ([18f9e4c](https://github.com/perfectra1n/gea/commit/18f9e4cc5818c24c37dcf61ddb84b1cc10537d80))
* **checks:** count a warning check as failed, as Gitea's merge gate does ([cdf5229](https://github.com/perfectra1n/gea/commit/cdf5229945af45ffe642d231f7f860f9915504d5))
* **checks:** read a 404 for a commit's status as no checks, in either shape ([b94b3e8](https://github.com/perfectra1n/gea/commit/b94b3e8b99824a627b24f325ab6301db7d9bbca7))
* **cli:** --stat names both sides at zero when nothing changed ([606b3a4](https://github.com/perfectra1n/gea/commit/606b3a433f958ebabac9146267a356fcc618076c))
* **cli:** a ** inside a path component is a single * ([e99f222](https://github.com/perfectra1n/gea/commit/e99f222257f5a5e3fdedb35df01a790ba7d74f4a))
* **cli:** a ^ class is not negated in a required status context ([d857455](https://github.com/perfectra1n/gea/commit/d857455a2fbcf62d02f59fdb9e50798cb8596a48))
* **cli:** a 0 position in --comments-file is no position ([36d4699](https://github.com/perfectra1n/gea/commit/36d4699c29cae2d859039d0bac253b5f1def4588))
* **cli:** a backport kept still picking is not reported as picked ([7793d4f](https://github.com/perfectra1n/gea/commit/7793d4f460c6bf2ed0bd5a0d5e1185ec89489efc))
* **cli:** a backport pick git could not commit is a failure, not a conflict ([6f9ae4c](https://github.com/perfectra1n/gea/commit/6f9ae4cf09866ade33146456ac7dbfe0c7543967))
* **cli:** a brace alternative ending in / matches its directory ([ddb012e](https://github.com/perfectra1n/gea/commit/ddb012e8c7fcbe2b2dc452715c6f28a2a72ef390))
* **cli:** a branch a rebase or bisect holds in another worktree is in use ([13c768b](https://github.com/perfectra1n/gea/commit/13c768b4afb602468fe042a4642cbd768346b68e))
* **cli:** a branch cut from the updated base is not the merged pull request's ([38911df](https://github.com/perfectra1n/gea/commit/38911dfcc9be465d75aa70c206e50778fd9bed30))
* **cli:** a broken -p glob fails a download only when nothing at all was picked ([d0e68ff](https://github.com/perfectra1n/gea/commit/d0e68ff9c4537f4c713b61d93aad1ceb468fa385))
* **cli:** a checkout refused over files to overwrite and to remove names both ([1a5b7cd](https://github.com/perfectra1n/gea/commit/1a5b7cda06dbde54e09ca9b6be77afd010922e5f))
* **cli:** a commit's subject is its whole first paragraph, as %s reads it ([836a330](https://github.com/perfectra1n/gea/commit/836a330465ea02baf0653eeedd8a662cd375751e))
* **cli:** a directory-form glob never matches the file at its literal path ([ea9661c](https://github.com/perfectra1n/gea/commit/ea9661c824b88227b417ce56fdccbdc0d1e5e89f))
* **cli:** a dry run of pr clean stops at the local branch's first write ([eacb43e](https://github.com/perfectra1n/gea/commit/eacb43ef790c26368df01b3911a16636866a1bcf))
* **cli:** a failed fallback fetch of the head branch is explained, not raw ([fb2cf45](https://github.com/perfectra1n/gea/commit/fb2cf455ff3150d3203fe3171e031bff79b99ce8))
* **cli:** a failed pull request scan is not taken for none ([cb0acdf](https://github.com/perfectra1n/gea/commit/cb0acdf950cc0e6c7ffade2cf9f6b5a2340f21b9))
* **cli:** a fast-forward git refuses on a lagging, clean branch is git's own failure ([6ce28a3](https://github.com/perfectra1n/gea/commit/6ce28a380ad8f93b8ac1c224542807433cb384b7))
* **cli:** a fork's head is a branch's pull request only when the branch tracks it ([af53505](https://github.com/perfectra1n/gea/commit/af53505dd57ffa660915f542c43131dbe16ad995))
* **cli:** a leading / anchors a path glob to the root ([e41f45a](https://github.com/perfectra1n/gea/commit/e41f45af1edacf9a33d71ab54860c25cb3c3d183))
* **cli:** a local branch that cannot be checked is kept, never called none ([7fc3ad9](https://github.com/perfectra1n/gea/commit/7fc3ad99e8deac21895eec46f356b500b37b8c12))
* **cli:** a missing refs/pull/N/head is no ref however its 404 reads ([8bfe9b3](https://github.com/perfectra1n/gea/commit/8bfe9b3a215f2c221f622f90eeed718f6bb6a050))
* **cli:** a path pattern of the root on its own matches the whole tree ([69e3f0b](https://github.com/perfectra1n/gea/commit/69e3f0b9920c49107b8dcb1db576c29933636206))
* **cli:** a pull request command on a pr/&lt;N&gt; branch finds its recorded pull request ([e859deb](https://github.com/perfectra1n/gea/commit/e859debeee578d30e95bf68f04aad539100285f7))
* **cli:** a refused switch to the base says what git said ([f976213](https://github.com/perfectra1n/gea/commit/f9762139db0068fbd0f9b0c92786811194ff8867))
* **cli:** a renamed copy of the head is found again after a merge commit ([684ab45](https://github.com/perfectra1n/gea/commit/684ab457bbaab1875a1982e04e046f18aad871a6))
* **cli:** a review comment on a renamed file's old name is refused ([cb68060](https://github.com/perfectra1n/gea/commit/cb68060c11768cd4df19256664152e0d8154c535))
* **cli:** a single -p that picks nothing is refused as a name lookup, and \ is documented ([2ab0da3](https://github.com/perfectra1n/gea/commit/2ab0da3993a56c8a99d7858ceaf2d084dc42e205))
* **cli:** a typed branch falls back to the record only after a complete scan ([d380b02](https://github.com/perfectra1n/gea/commit/d380b02b9b27c79874c37262a3442954c8b7bd83))
* **cli:** a typed branch finds the pull request pr checkout recorded on it ([16c7e7a](https://github.com/perfectra1n/gea/commit/16c7e7a87056e82b595e70f82aaeb20abc6d846c))
* **cli:** a typed branch is the pull request whose head it is before any record ([7d774f7](https://github.com/perfectra1n/gea/commit/7d774f74e374619b994e837a5f0e38e19f526598))
* **cli:** an empty -b or -F body on a review is a usage error, not a cancel ([f61ab52](https://github.com/perfectra1n/gea/commit/f61ab520b7b430cb3a519811b2bd15d51faceb16))
* **cli:** an open pull request wins over a closed one recorded on the branch ([e6c5693](https://github.com/perfectra1n/gea/commit/e6c56936381d1f5c95f5b6eb9d380641b283ee9a))
* **cli:** an undone backport is forgotten even when its branch is not deleted ([d19d71c](https://github.com/perfectra1n/gea/commit/d19d71c7553d1208c0a1c23581a80c9bbf744853))
* **cli:** check a fetched remote commit is here, asking again if the ref moved ([3ac591b](https://github.com/perfectra1n/gea/commit/3ac591be520e4af6290c42531da33d960543ce67))
* **cli:** defang pr checks --watch progress lines ([6950130](https://github.com/perfectra1n/gea/commit/69501301bebbdd7e243072bee3b265995baa5c8f))
* **cli:** download -p matches a name with glob characters as a name first, ignoring case ([767d436](https://github.com/perfectra1n/gea/commit/767d436f90421b85710943901213460307686c58))
* **cli:** download -p reads [^a] as a negated class, as --path does ([89ac84e](https://github.com/perfectra1n/gea/commit/89ac84e5a30dff33041d25034f14866b271141a1))
* **cli:** download -p refuses a glob that does not compile, saying why ([68048ca](https://github.com/perfectra1n/gea/commit/68048ca8788a6db3665689cfc180de4a0730adcf))
* **cli:** each refused pr review --in-editor session keeps its own draft ([63eef09](https://github.com/perfectra1n/gea/commit/63eef097e1b49ee98436845c0444ca20bc528a48))
* **cli:** every git command that takes a revision ends its revisions with -- ([09cc14e](https://github.com/perfectra1n/gea/commit/09cc14eb35f2847d58476a9dca33df9b809f260a))
* **cli:** git's refusal over local changes is not called files in the way ([570c049](https://github.com/perfectra1n/gea/commit/570c049c19dac1798ebda1730ff870bd3b456c54))
* **cli:** hints for per-user actions carry --login and --sudo ([4f383d7](https://github.com/perfectra1n/gea/commit/4f383d7f9b54b32922f291dc4ac608a1dacf4f9a))
* **cli:** hints in secret, git-hook, stopwatch and issue create name the instance ([01f461b](https://github.com/perfectra1n/gea/commit/01f461b23134c99d008cda0c4b10ff42debba2b2))
* **cli:** hints quote commands that paste into a shell as they are ([789798d](https://github.com/perfectra1n/gea/commit/789798d3ccb4d2a7e22d335fa573795d9745a723))
* **cli:** hints quote commands that paste, with bare words for what is unknown ([efdb864](https://github.com/perfectra1n/gea/commit/efdb864079dbf762477fc032aa12fd88ec5f6cae))
* **cli:** name a deleted fork's head as Gitea's merge message does ([32fb74c](https://github.com/perfectra1n/gea/commit/32fb74c8415e5ad27f25dcc0a540b7c761ceb118))
* **cli:** name branches as refs/heads/ where a tag could shadow them ([42820b4](https://github.com/perfectra1n/gea/commit/42820b438f755684889834aec38217c5b17983c8))
* **cli:** only a head that kept moving is called force-pushed ([916c2c3](https://github.com/perfectra1n/gea/commit/916c2c3c28d3062c78397eb720ca59f52bcc11b4))
* **cli:** pasteable hints, typed-branch lookups and download globs, with shared plumbing merged ([cac6570](https://github.com/perfectra1n/gea/commit/cac6570bef37050a7fda1ca2a388c5a972f013ac))
* **cli:** pr -m digits name the milestone with that title before an id ([00247aa](https://github.com/perfectra1n/gea/commit/00247aa31b873be066cd077f92b7351f0ab1f595))
* **cli:** pr backport --continue checks a backport without recording it ([9d1c554](https://github.com/perfectra1n/gea/commit/9d1c55486b0bf60093f764a74f56b3fd32313f1c))
* **cli:** pr backport --continue records picked only for a branch with commits ([ee595ea](https://github.com/perfectra1n/gea/commit/ee595ea870989490a87d8a99e263de3216cfb913))
* **cli:** pr backport --continue says how to drop a backport with nothing on it ([feb824e](https://github.com/perfectra1n/gea/commit/feb824e95fad8ef946352d868e65a755703036f0))
* **cli:** pr backport finds or refuses an unreported merge base, never picking the tip alone ([ca6eaea](https://github.com/perfectra1n/gea/commit/ca6eaeadcbd4edd0acca7e0010dfa0a4ce60dd27))
* **cli:** pr backport forgets only its own missing worktree ([c567abf](https://github.com/perfectra1n/gea/commit/c567abf8ca73c56198d350db765d9c0e0888c7f8))
* **cli:** pr backport keeps a branch for --continue only if it is this repository's ([8b273d6](https://github.com/perfectra1n/gea/commit/8b273d6a2076177c201ee0d73ca065671626655b))
* **cli:** pr backport picks a fast-forward's own commits when its head merged the base ([4730943](https://github.com/perfectra1n/gea/commit/47309436bd9596d80d93f012858c3f87f947a4e2))
* **cli:** pr backport picks a rebase-merge's rebased commits ([d3cae93](https://github.com/perfectra1n/gea/commit/d3cae9350347eddcc4a61397a70d91ed7fec74f2))
* **cli:** pr backport refuses a --to given twice ([f3746ea](https://github.com/perfectra1n/gea/commit/f3746eaa3a307d667ba38e42525239e6ffe6529d))
* **cli:** pr backport refuses a branch name the server already has, before picking ([eb36190](https://github.com/perfectra1n/gea/commit/eb36190ede9b0d3d1d863999cc2c8e5898650864))
* **cli:** pr backport refuses a pull request with no base branch up front ([ac0b638](https://github.com/perfectra1n/gea/commit/ac0b6387463c6975340c9d3da151a8d407d5cca2))
* **cli:** pr backport refuses targets whose backport branches collide ([3b66bbd](https://github.com/perfectra1n/gea/commit/3b66bbd51c338cf6102e892d60242dd201c080d8))
* **cli:** pr backport removes no directory above a worktree outside gea/backport ([575e67c](https://github.com/perfectra1n/gea/commit/575e67c8ddef8b6c6796b040557084b03f2a01e9))
* **cli:** pr backport skips a target that has the change, even if the branch name is taken ([cf20d51](https://github.com/perfectra1n/gea/commit/cf20d516b9e22b5bdcf37ff00bdab37796d75b25))
* **cli:** pr backport stops skipping empty picks when a skip does not move on ([f588136](https://github.com/perfectra1n/gea/commit/f588136bed28ebb5962f48e01d022fbd02428817))
* **cli:** pr backport takes the merge-commit path only for a real merge of the head ([9c5fc62](https://github.com/perfectra1n/gea/commit/9c5fc620ab5376bc7e555d04e3047b71192765f7))
* **cli:** pr backport to one target fails with that target's own error ([0587e61](https://github.com/perfectra1n/gea/commit/0587e61643d0d048c0f19a4a185c7775158a2457))
* **cli:** pr backport undoes a backport whose push the server rejects ([45957c4](https://github.com/perfectra1n/gea/commit/45957c48bd5bf3ea21daa3b49912832255271b8d))
* **cli:** pr backport walks the landed commits no further than the merge base ([2aa030a](https://github.com/perfectra1n/gea/commit/2aa030a57a6725f07bb4898e5439dec9551e7c84))
* **cli:** pr backport words an unfinished backport by its state ([60548d0](https://github.com/perfectra1n/gea/commit/60548d0e34f2afec61b049b2d4e9217bcfc87780))
* **cli:** pr checkout --worktree puts the worktree on the branch ([fcc6d0c](https://github.com/perfectra1n/gea/commit/fcc6d0c383661eb9cadc20deb99e59afa0d5da54))
* **cli:** pr checkout --worktree refuses a taken path before moving the branch ([aa0fc40](https://github.com/perfectra1n/gea/commit/aa0fc4013c731eaab0bf61a85352b90a7f5a1b56))
* **cli:** pr checkout --worktree says where the branch it detached from is in use ([baefd66](https://github.com/perfectra1n/gea/commit/baefd6647e24ddabae39a479a00d8246152b75fc))
* **cli:** pr checkout configures the branch only once the switch to it succeeds ([7b7b6b6](https://github.com/perfectra1n/gea/commit/7b7b6b6d5a011a8e6c6a44897e3b7ec45f8934c2))
* **cli:** pr checkout fast-forwards over edits git can carry, as repo sync does ([5c7ce25](https://github.com/perfectra1n/gea/commit/5c7ce2578029a1542996047aaf3636994d429e5d))
* **cli:** pr checkout names a fork's head pr/&lt;number&gt; ([725b93b](https://github.com/perfectra1n/gea/commit/725b93bd667873f7cc7614c50b011dc362b2d71f))
* **cli:** pr checkout never fetches a pull ref the remote does not advertise ([142b173](https://github.com/perfectra1n/gea/commit/142b173c35392164368ef9ee8f8fc821adb15225))
* **cli:** pr checkout offers no --detach or -b over a rebase in this worktree ([86fd00a](https://github.com/perfectra1n/gea/commit/86fd00a16959b4891269841b380547f7530a559a))
* **cli:** pr checkout records the pull request on the branch it makes ([8b478cf](https://github.com/perfectra1n/gea/commit/8b478cf8f0f4d4ba65b841e612ac9398d1dc21c3))
* **cli:** pr checkout refuses a branch checked out in another worktree ([29fd821](https://github.com/perfectra1n/gea/commit/29fd82125ae47bf8c5e36c86a285250f40ead9a7))
* **cli:** pr checkout says how to restore a branch it moved before a refused switch ([4f3af54](https://github.com/perfectra1n/gea/commit/4f3af54511b56315b9a17ec1983747efc82e25c1))
* **cli:** pr checkout says to finish a rebase or bisect here when it is this worktree's ([482cbbe](https://github.com/perfectra1n/gea/commit/482cbbe828083b8c7e227731b907df6582565683))
* **cli:** pr checkout writes the checked head with a compare-and-swap ([ba338e0](https://github.com/perfectra1n/gea/commit/ba338e0ef777b36625ab5a0c1bc0c997fe00b84a))
* **cli:** pr checks --required on a base requiring nothing says success in JSON ([9518cb5](https://github.com/perfectra1n/gea/commit/9518cb5a67e0a4cc205e2a0896ee3e75c9a43ddc))
* **cli:** pr checks --watch keeps a failure to show the last state when it times out ([5283d64](https://github.com/perfectra1n/gea/commit/5283d648aca62da8a8250c5eaf8dc91f388a8e21))
* **cli:** pr clean and merge -d name the files a switch would overwrite and remove together ([82c97f7](https://github.com/perfectra1n/gea/commit/82c97f7511eaef54085708f6d8fa6f6905a92001))
* **cli:** pr clean and merge -d name the untracked files a switch to the base would remove ([f5b9bf5](https://github.com/perfectra1n/gea/commit/f5b9bf5cab16969852727e71cf736db929ba6b68))
* **cli:** pr clean compares the head branch with where the pull request was merged ([3044ec9](https://github.com/perfectra1n/gea/commit/3044ec9df89c5f313f0ba6713cc35a4668477e1a))
* **cli:** pr clean keeps a branch found by commit that is someone else's ([bebcf32](https://github.com/perfectra1n/gea/commit/bebcf329fce03df0f9755a3a77e3bf8fd7065691))
* **cli:** pr clean names the untracked files a base fast-forward would remove ([c7e5dad](https://github.com/perfectra1n/gea/commit/c7e5dad13843a6d51b857b362db6eb5a32779b33))
* **cli:** pr clean never leaves you switched to the base when it deletes nothing ([7767c53](https://github.com/perfectra1n/gea/commit/7767c53931fb850c2ba54e5ffaaa7d0c05555ee6))
* **cli:** pr create --agit never names pull request 0 in its note ([2dbb83f](https://github.com/perfectra1n/gea/commit/2dbb83fd5fae1fafd7eae5042d6de8a6cba0e82f))
* **cli:** pr create --agit says what to apply only once the push made the pull request ([7572669](https://github.com/perfectra1n/gea/commit/757266938aaf0b1dc2aae0d9e04691ce92bbd145))
* **cli:** pr create --fill counts and chooses its commit from the same records ([35cb1ec](https://github.com/perfectra1n/gea/commit/35cb1ec3b1c5728713470c111b3cd855cd92713d))
* **cli:** pr create --fill-first takes the first commit even when its message is empty ([48861a2](https://github.com/perfectra1n/gea/commit/48861a2afca923a094a09eca024b015248e175bc))
* **cli:** pr create --fill-first takes the first commit with a subject ([fc0f09a](https://github.com/perfectra1n/gea/commit/fc0f09a8a996b14d00b3d2e38cf98088d731d4f3))
* **cli:** pr create -w refuses --fill-verbose, --no-maintainer-edit and --remote ([d604676](https://github.com/perfectra1n/gea/commit/d6046766abc159c4a7b1ff9252b75f8864d7d235))
* **cli:** pr create's steps after an AGit push use the number the push named ([650754e](https://github.com/perfectra1n/gea/commit/650754e2341d5bcd11285d5263968e66c296857f))
* **cli:** pr edit refuses [@me](https://github.com/me) and your own login as reviewer added and removed ([5eb9a36](https://github.com/perfectra1n/gea/commit/5eb9a3674ce719480a3400b5669c2054b517b9d2))
* **cli:** pr list --local agrees with pr view on the current branch ([2524b3f](https://github.com/perfectra1n/gea/commit/2524b3fede8f0bca9dd3599fc74b9d09e36022ff))
* **cli:** pr list --local keeps a row whose checks cannot be read ([ff1bdeb](https://github.com/perfectra1n/gea/commit/ff1bdebf92ed0acc06435c2d662bff60c4af1e90))
* **cli:** pr list --local lists every branch unless -L is given ([9199313](https://github.com/perfectra1n/gea/commit/91993139a9a778534a19454814aac217741253bc))
* **cli:** pr list --local lists the current branch first, so -L keeps it ([6bbd483](https://github.com/perfectra1n/gea/commit/6bbd48320cfb6605353306b4234f83e9c2e4722c))
* **cli:** pr list --local matches a protected name only to an open pull request ([98541f8](https://github.com/perfectra1n/gea/commit/98541f8d39b6c82e9a2b0f9e91571e5786bf73a0))
* **cli:** pr list --local reads -L 0 as 1, as every list does ([12870a9](https://github.com/perfectra1n/gea/commit/12870a979d70e9d279d218fdaedb10ecd7e3f686))
* **cli:** pr list --local reads a recorded pull request as pr clean does ([355f4bf](https://github.com/perfectra1n/gea/commit/355f4bf2095fd86ea88da6b627b2cf286f05d4ea))
* **cli:** pr list --local shows an open pull request over a closed recorded one ([5f51950](https://github.com/perfectra1n/gea/commit/5f51950862314d1f651bf43d4ad229d289cac001))
* **cli:** pr list --web carries --sort and --no-assignee, and refuses --draft ([1f02c00](https://github.com/perfectra1n/gea/commit/1f02c00e90c838561089e76e7f482e2a643829a6))
* **cli:** pr pin --position on a pinned pull request says it moved it ([c879f8f](https://github.com/perfectra1n/gea/commit/c879f8f312dc823c0db3a343b677177b35fd0206))
* **cli:** pr review --in-editor ignores a blank line between a comment and the diff ([923ba7c](https://github.com/perfectra1n/gea/commit/923ba7ce8d294991ec4cac96cba67d27c3f2f302))
* **cli:** pr review --in-editor keeps trimmed blank lines and refuses stray ### ([62e3436](https://github.com/perfectra1n/gea/commit/62e34361532b5721066c6cbee7d4485adecf491e))
* **cli:** pr review --in-editor lists comments on earlier commits apart ([0a7e368](https://github.com/perfectra1n/gea/commit/0a7e368130e3ccf078196797737b15b8f137ed77))
* **cli:** pr review --in-editor never drops a body given with -b ([8f3c542](https://github.com/perfectra1n/gea/commit/8f3c5424109c4fa909360a231da8a2cb65258099))
* **cli:** pr review --in-editor refuses a blank line it cannot tell from the diff's ([4d24bfb](https://github.com/perfectra1n/gea/commit/4d24bfba614170c3b8f11478793266b1237284e2))
* **cli:** pr review --in-editor refuses a head that moved under its diff ([72fc6e5](https://github.com/perfectra1n/gea/commit/72fc6e529342f067ba43e234cace61b1fd11c13d))
* **cli:** pr review --in-editor refuses an empty line again, saying how to write one ([d4e5aa9](https://github.com/perfectra1n/gea/commit/d4e5aa91f18c53031ddfd2064fb3ef2cd904f04b))
* **cli:** pr review delete --review takes one id per flag ([a8827ee](https://github.com/perfectra1n/gea/commit/a8827ee54b42b55a64ff9f42b06317de97e54875))
* **cli:** pr review dismiss -e cancels on an emptied buffer ([28fe4eb](https://github.com/perfectra1n/gea/commit/28fe4eb608236dd5da23ef0de018bb7f9229fa17))
* **cli:** pr review places existing comments by whether their line still reads the same ([5b16d07](https://github.com/perfectra1n/gea/commit/5b16d07d15b1904fed08a2106de6bff394b7daa0))
* **cli:** pr view and pr review list spell a team reviewer the same way ([40ba8f4](https://github.com/perfectra1n/gea/commit/40ba8f424f91e23939c25a52616b4129272b5f23))
* **cli:** quote every name in a printed git command ([2020a25](https://github.com/perfectra1n/gea/commit/2020a25fd79527d13bba212ec729b48ba2ff1ef6))
* **cli:** repo sync fast-forwards over edits git can carry, naming only those it refuses ([f9bc789](https://github.com/perfectra1n/gea/commit/f9bc78970a4c721386a45e25e9f18619f71a99b9))
* **cli:** repo sync moves the checked-out branch to the remote's own tip ([f0b5ba0](https://github.com/perfectra1n/gea/commit/f0b5ba0067079c0b0a56ea8f38b1acdd34f0d730))
* **cli:** repo sync names uncommitted changes in the way, not a divergence ([59b57fb](https://github.com/perfectra1n/gea/commit/59b57fb3c39c3d25c1e6be5638392e8cb03cd0a2))
* **cli:** say in the checks help that a warning status counts as failed ([6781034](https://github.com/perfectra1n/gea/commit/678103461e00c992442c10739ebf7280d4120340))
* **cli:** say where the base branch is checked out when pr clean cannot switch ([2abe14b](https://github.com/perfectra1n/gea/commit/2abe14b4c84f255792d3abf8d18bfd250233f881))
* **cli:** stopwatch and times start hints carry the -R typed ([073f77e](https://github.com/perfectra1n/gea/commit/073f77ee59ff63103e139ff815e4691873a93261))
* **cli:** the current branch falls back to its record only after a complete scan ([bf039bd](https://github.com/perfectra1n/gea/commit/bf039bdbe6243490cec7c15845d5049a63946088))
* **cli:** untracked files git would remove are said as removed, not overwritten ([b3b0c9d](https://github.com/perfectra1n/gea/commit/b3b0c9df8e54044fdf21466e482577e8e164ed19))
* **commit:** a failed branch or tag lookup does not override a short id the commit lookup resolved ([b8d2d2b](https://github.com/perfectra1n/gea/commit/b8d2d2b90f41b35a4c0b3c3bb0d8210eddfcb734))
* **commit:** resolve a short hex value as a ref and as a commit prefix, and refuse when they differ ([dff6df7](https://github.com/perfectra1n/gea/commit/dff6df763d22667903de966f01534ed1c313e14c))
* **commit:** take any short hex revision for a commit id and check the answer starts with it ([cb07adf](https://github.com/perfectra1n/gea/commit/cb07adfbef1ba80a68f61bd329845466fc7a8d4b))
* **completion:** ask the keyring only when completing will ask the instance, keep each answer that arrives in time, and respect --org, --user and --static ([4384e2a](https://github.com/perfectra1n/gea/commit/4384e2ad0689cd06663ecfff5cf8975cdc8ff61f))
* **completion:** break bash words where readline does, offer assignees only for assignees, and let a new command win over an old alias ([2025ebf](https://github.com/perfectra1n/gea/commit/2025ebff8b2088a0a4004f8ce5b3cb07eae25d61))
* **completion:** complete on zsh's first TAB, offer every name bash can take, list the state a command acts on ([b77801c](https://github.com/perfectra1n/gea/commit/b77801ced752da374348e6b2b0cf743b8f5745ef))
* **completion:** count bash's cursor in characters, keep an unmarked script static, and report the client's warnings in doctor ([3417f48](https://github.com/perfectra1n/gea/commit/3417f48366256fc59f96f59e2e0097e12e8168cc))
* **completion:** host-qualified repositories, quotes in bash, owners' boards and owners who are users ([f9ab762](https://github.com/perfectra1n/gea/commit/f9ab762229cfffab4145a773c7b86fa49c71c3a5))
* **completion:** read bash's line whole, complete bare team names in their organization, and ask nothing when there is nothing to ask ([0980d3d](https://github.com/perfectra1n/gea/commit/0980d3dae83dc40cb8235a6ddc3af9344e2abf8d))
* **completion:** search one owner's repositories by its id, read the command names from a list, and say what cannot be read ([b6cfa0b](https://github.com/perfectra1n/gea/commit/b6cfa0bd227663320f5226b27ef4a053f451a5ae))
* **completion:** stop an alias chain at a newer command, complete a placeholder alias's argument, and filter on the server where it can ([6f847f5](https://github.com/perfectra1n/gea/commit/6f847f593ddfe88c0396881aff2e65fd5971e957))
* **config:** check a client certificate and key each for what it is, and keep a key that only failed to read ([bbf78bf](https://github.com/perfectra1n/gea/commit/bbf78bfee59dba2b711448f387d66aebb61b6606))
* **config:** drop a lone client_key and an unsendable header on load ([a939f5c](https://github.com/perfectra1n/gea/commit/a939f5ca68bfceb9326d59e576b1e4ff8e7d6b21))
* **config:** drop a relative path or port 0 on load, and remove one broken header alone ([eec21ab](https://github.com/perfectra1n/gea/commit/eec21ab8da47c34a461e946cc3dfd548ee04e72e))
* **config:** drop only the bad half of a client certificate on load, and name each way back ([f47006c](https://github.com/perfectra1n/gea/commit/f47006c14d3f02bf4d54cd5ea66778f10db68e6c))
* **config:** load past an ssh_host that is not a host ([0011312](https://github.com/perfectra1n/gea/commit/0011312d6f599ee85f98517e97ab1a6430cc1d15))
* **config:** remove a stored header whose name holds a colon or is empty ([c590991](https://github.com/perfectra1n/gea/commit/c590991333cc6bb261878854e892867e0edc57ef))
* **config:** remove any header by name, keep a certificate's pair together on load ([9e1b3ad](https://github.com/perfectra1n/gea/commit/9e1b3adb8ee21970d66d4194ad74106ceb989694))
* **config:** take a client certificate renewed in place, and a login's certificate and key as a pair ([4c3500d](https://github.com/perfectra1n/gea/commit/4c3500d62a663076e91b51b7d6ade1ffce149131))
* **context:** keep the instance's SSH port when ssh_host names none ([791deb1](https://github.com/perfectra1n/gea/commit/791deb1269b86d6caf27a5ab831a67b82c404e55))
* **context:** match an ssh_host on port 22 to a remote that names no port ([7acdc6f](https://github.com/perfectra1n/gea/commit/7acdc6f8f9839e71a953dc7049943c2c6fe64801))
* **context:** name the ssh_host fix through the shared command builder ([0fa5384](https://github.com/perfectra1n/gea/commit/0fa5384657775f3c1c21f6e0e86468e043e73a4c))
* **context:** read an owner named like the subpath only when that install is alone ([935d900](https://github.com/perfectra1n/gea/commit/935d900e68ae8169ff65e232493af5e90272397a))
* **context:** read an scp-like remote's tail as a path, as git does ([225ad9a](https://github.com/perfectra1n/gea/commit/225ad9acb2d51c5d2f34f90d3b516ea22760c725))
* **context:** read an SSH remote's owner named like the subpath as the owner ([4156920](https://github.com/perfectra1n/gea/commit/4156920ea6a0d74befa03da0e02d2a047f90fb2e))
* **context:** resolve an SSH remote of a subpath install without ssh_host ([8d2107a](https://github.com/perfectra1n/gea/commit/8d2107a308c207ff8aa1bc08ef88dba9432fd917))
* **core:** give up on an ssh-agent that does not answer ([dfc7f5c](https://github.com/perfectra1n/gea/commit/dfc7f5c99a83df9b8489092cb323290d75daf102))
* **core:** never read a password's refusal as a two-factor prompt from a word in it ([e3495ca](https://github.com/perfectra1n/gea/commit/e3495cabae829f0daa3e33228d1c06e95c939a0b))
* **core:** read a local branch's upstream from its configuration, which a single-branch clone's refspec does not hide ([9b25557](https://github.com/perfectra1n/gea/commit/9b25557e2f880b35b42205ff03524f7f81e57583))
* **core:** read a local branch's upstream whatever its remote is called, and for a branch tracking a local one ([d051e46](https://github.com/perfectra1n/gea/commit/d051e46f3508b930918b34b33adc3ddddc014738))
* **core:** read Gitea's 401 to a password as a wrong login or password on every route ([6a4c81f](https://github.com/perfectra1n/gea/commit/6a4c81ffb11a938a35585dc58c5906766f96c243))
* **core:** read Gitea's refusals of a password on every route of a password client ([12e5d59](https://github.com/perfectra1n/gea/commit/12e5d59c81523be65780823ee31b2e192775d139))
* **core:** report an unreachable redirect target as that, with network advice ([c1cf35a](https://github.com/perfectra1n/gea/commit/c1cf35a181b98f16f08d413af7b8d01cda1de021))
* **core:** run a command that needs no credential when the signer cannot be built ([55f55c6](https://github.com/perfectra1n/gea/commit/55f55c627befeb73e13743f575daef43709f61c5))
* **core:** say an ssh-agent is unsupported off unix before reading SSH_AUTH_SOCK ([b0d65bf](https://github.com/perfectra1n/gea/commit/b0d65bf1787ecb9a8c0e782719d6337af5a97d92))
* **core:** sign each redirect hop and refuse a redirected write, in the transport's one redirect loop ([194b210](https://github.com/perfectra1n/gea/commit/194b21026c55f826e2a8fbc02c64c813d6f4511e))
* **core:** sign Sudo and the two-factor code, and name the instance in an agent's errors ([764b791](https://github.com/perfectra1n/gea/commit/764b791942c605bf5dacbbd6fd3f4e638aa27957))
* **core:** sign what Gitea verifies, and nothing an old agent makes ([1cbda20](https://github.com/perfectra1n/gea/commit/1cbda2034d0bc717c49349db1d986c0e73c8ef50))
* **core:** tell an ssh-agent that did not answer from one that refused ([b889763](https://github.com/perfectra1n/gea/commit/b889763ef12712d35459affc8a934290369e5fe7))
* **doctor:** report a runtime that will not build on the check it is about, and warn only across a major version ([51076bb](https://github.com/perfectra1n/gea/commit/51076bbd6d638e36b7e400182d68411cdde7e039))
* **doctor:** report aliases a newer command hides ([7c7c163](https://github.com/perfectra1n/gea/commit/7c7c163ac608fa8e45317986657edcd6d5bfb30f))
* **doctor:** report an unresolvable repository and the runtime's warnings, and trust only an exact SSH host ([5235365](https://github.com/perfectra1n/gea/commit/5235365ad914706e4c4124db534382f5a5b7d314))
* **doctor:** report every environment problem and stale script, and trust no machine as an SSH alias ([4a5c549](https://github.com/perfectra1n/gea/commit/4a5c549e9cb5d627775b1df6897286be4e58ea6c))
* **doctor:** warn about an SSH remote only when it matters, and find gea on PATH as a shell does ([bf91417](https://github.com/perfectra1n/gea/commit/bf91417414f6dc8f8a5b462a1667f35a9d1702dd))
* **issue:** a bare date given to list --until includes that day ([1652518](https://github.com/perfectra1n/gea/commit/16525186216f451b81f28007515f264ddae95b40))
* **issue:** attach each file as its own step after a write, check names on a rename and on the comment's own attachment route, and name the right group in hints ([d670767](https://github.com/perfectra1n/gea/commit/d670767d3fd8e2791c19d7cb59729b1ef0d7730b))
* **issue:** attach files to an edited comment without editing it when no text is given ([3eb8c38](https://github.com/perfectra1n/gea/commit/3eb8c381225e88143f26f4c9a0672815fc638a82))
* **issue:** build comment and attachment hints with the shared command builder ([9594a91](https://github.com/perfectra1n/gea/commit/9594a91feb54c972b207f303f07070cd037610f9))
* **issue:** check every attachment name before any upload, and replace one only after uploading ([7da4c4a](https://github.com/perfectra1n/gea/commit/7da4c4a9a732fa2f8537dac9797ea0e61bcba415))
* **issue:** count a lock or unlock as done when only the read after it failed ([4fc098a](https://github.com/perfectra1n/gea/commit/4fc098a694c62b8675fe5c404de982717cfef938))
* **issue:** find boards and other issues before composing, tolerate an unreadable board listing, and quote hints ([8ae9841](https://github.com/perfectra1n/gea/commit/8ae98415d699534395d74ab30a9dc79b32af6a63))
* **issue:** head a partly-done edit that changed only labels as updated, not found ([ece5584](https://github.com/perfectra1n/gea/commit/ece5584780f47282aa0000809808e92ed59fb579))
* **issue:** keep the hint when a read after a lock fails ([54a6871](https://github.com/perfectra1n/gea/commit/54a6871bdd7da3f060a72201a7e26e4d06586a89))
* **issue:** let -b or -F seed the editor on issue and pr comment ([957088b](https://github.com/perfectra1n/gea/commit/957088b48a0f1af4108159f8915e9c02b6fc48f8))
* **issue:** name the instance and repository in the command a pull request refusal offers ([2c0b8ba](https://github.com/perfectra1n/gea/commit/2c0b8bad38f571cbeac91c0a750cf480a406cc14))
* **issue:** name the pull request a comment id belongs to when refusing it ([21172b4](https://github.com/perfectra1n/gea/commit/21172b4e0ae921539213fd7a75ad892038474770))
* **issue:** name the repository of a pull request given by URL in retries, and keep an edit's steps when the read that shows it fails ([1def45a](https://github.com/perfectra1n/gea/commit/1def45a669e6ecedb5cfe670fc47dc46a1468bf1))
* **issue:** print nothing when no upload went up, count what did, and name files by absolute path in retries ([e732871](https://github.com/perfectra1n/gea/commit/e73287140585f5e2b456e1eef9a713b8fa8a196e))
* **issue:** refuse what -w cannot carry on comment and create, try every file of an upload and report the rest, and name the repository in attachment retries ([6b65932](https://github.com/perfectra1n/gea/commit/6b659327bfa575d2b279857527e29e35963de1ad))
* **issue:** report every step after an edit's PATCH and a pr create's reviewer request, and name the repository in retries ([0767790](https://github.com/perfectra1n/gea/commit/0767790b4fd3d27a0d038eda2e1889639e277ea0))
* **issue:** run every step after a create and report what is left, refuse another user's boards and a two-way dependency, and refuse what --web cannot carry ([3ae7577](https://github.com/perfectra1n/gea/commit/3ae7577db9f24a2fafb26a257a3e18d9bbd75e1b))
* **issue:** say an issue is already in the asked-for state instead of claiming the change ([1bfa4ac](https://github.com/perfectra1n/gea/commit/1bfa4acca462a29cf6913526955606a751e479a7))
* **issue:** say that a lock reason was not changed on a locked issue ([0420467](https://github.com/perfectra1n/gea/commit/0420467054d41030a822e159fdd43e98aad8759e))
* **issue:** take a due date's day as written, not the UTC day of its instant ([e8ae65c](https://github.com/perfectra1n/gea/commit/e8ae65ce7d29d03378cdc2fe2cc453d6bf2cfa7a))
* **milestone:** name the instance and repository in the title-clash hint ([57c10e4](https://github.com/perfectra1n/gea/commit/57c10e4d1f29fe31c1fc53ad386f079eab9ddb09))
* **milestone:** refuse a title clash before reading the description ([b147e8e](https://github.com/perfectra1n/gea/commit/b147e8e64903f550793ebf5ea5cc3a698be3302f))
* **milestone:** say an existing milestone is unchanged when --update-existing has nothing to change ([5d2c193](https://github.com/perfectra1n/gea/commit/5d2c1930c59c8f9859310b6d3d66ece45e8222a3))
* **milestone:** say an issue is already in, or not in, the milestone ([61aa9d4](https://github.com/perfectra1n/gea/commit/61aa9d488cbcf6c6ec10c3c54fa7972c30d6d088))
* **milestone:** seed create --update-existing -e with the milestone's description ([0f4aca4](https://github.com/perfectra1n/gea/commit/0f4aca4040e5dd632451bb3aa50d349048b573bc))
* **milestone:** treat --update-existing values the milestone already has as no change ([bbb4cf6](https://github.com/perfectra1n/gea/commit/bbb4cf6c4db70476cf4a01a452ff3605b948d85e))
* **milestone:** trim an edited title, and refuse a blank one or one another milestone has ([68c2be2](https://github.com/perfectra1n/gea/commit/68c2be27fc98fffcbb827564707c6edfc885195b))
* **mirror:** no credential warning for an ssh address that names only a login ([8bfa57b](https://github.com/perfectra1n/gea/commit/8bfa57b8cbf2a330c58d4ce038a7fd4d9a8147b1))
* **mirror:** word the credential warning by its cause, and read parameters after # too ([30cb47f](https://github.com/perfectra1n/gea/commit/30cb47f695a74e4a1282108b5c0a51b8f1839f1d))
* **pr:** --stat over no files prints nothing, as git diff --stat does ([e580861](https://github.com/perfectra1n/gea/commit/e5808617b907fe16667ee0b54042818ecb3d76dd))
* **pr:** a --path glob also matches as a directory with its trailing slash, and as a file name at any depth ([7eb0f32](https://github.com/perfectra1n/gea/commit/7eb0f325bc705edbfbacc855f2afc36541cea51b))
* **pr:** a --path glob matching a directory matches what is under it, and a trailing '/' means only directories ([542ad09](https://github.com/perfectra1n/gea/commit/542ad09a4c8c02f0c051a9afd86dc0c51ab21984))
* **pr:** a --path pattern with glob characters also matches the path it spells ([f28837c](https://github.com/perfectra1n/gea/commit/f28837c41efca8531da4bd24506a17c7cdaedb89))
* **pr:** a comment under "\ No newline at end of file" lands on the line before it ([0a01138](https://github.com/perfectra1n/gea/commit/0a011385b455d195a11ec05bf7b584bd065372f5))
* **pr:** a conflict kept by pr backport --keep shows what was opened and names the targets not reached ([1dff289](https://github.com/perfectra1n/gea/commit/1dff2893b6184fe6341e4646a4f3988056281009))
* **pr:** a head branch tracking the base is still the head branch for pr clean and merge -d ([362fe0f](https://github.com/perfectra1n/gea/commit/362fe0fab66bd10ed903a2f58102213d5a6cc087))
* **pr:** a kept backport conflict names --continue, and the AGit update hint pr create, with --host and -R ([ac888a7](https://github.com/perfectra1n/gea/commit/ac888a726188633384a39bcdef60b22607cc3e0e))
* **pr:** a review comment outside the diff names pr files for the pull request, with --host and -R ([fb05e37](https://github.com/perfectra1n/gea/commit/fb05e3727504738c814c5d21f945cf404b77e57e))
* **pr:** backport's remaining refusals name --continue with --host and -R, and the AGit update hint names the base ([da072bb](https://github.com/perfectra1n/gea/commit/da072bb7513631b2674a2157b1c51538b1d98124))
* **pr:** carry a non-default -i into the command that resumes a timed-out pr checks --watch ([06f209b](https://github.com/perfectra1n/gea/commit/06f209b83acbe2de60b7ed996fec4f9361b3a639))
* **pr:** check team reviewers before pr create opens the editor ([f501e4d](https://github.com/perfectra1n/gea/commit/f501e4d728432bab8bbfee84c83acc764a7a4cea))
* **pr:** checking out the current branch's pull request again fast-forwards it ([d93368e](https://github.com/perfectra1n/gea/commit/d93368e598520839d2cffa9b70658a3f6c69b2c1))
* **pr:** create -w carries only the branches, so refuse a title, body or --fill, and open the page without assembling one ([bbeec19](https://github.com/perfectra1n/gea/commit/bbeec194940c552c21a13148c8b3f0f25bd32835))
* **pr:** defang the server's text in pr view and the pr list row ([0d8966c](https://github.com/perfectra1n/gea/commit/0d8966c3e60ea2a6c04b44088c5abe4c146ab841))
* **pr:** each brace alternative of a --path glob is read by its own shape ([5c0f1c7](https://github.com/perfectra1n/gea/commit/5c0f1c7353fd0ccb985596fd837dea79e319bbae))
* **pr:** keep a head branch another open pull request uses as its head, as well as one it is based on ([52962bb](https://github.com/perfectra1n/gea/commit/52962bb1ac93e5265936aa2548b2df8afdabb18e))
* **pr:** keep an editor review's comments on every failure after the editor ([8230f87](https://github.com/perfectra1n/gea/commit/8230f87e3af2fdcb36098a8fb7e1baa21df749aa))
* **pr:** never delete the base or default branch, and keep a server head branch that moved ([4b4f3fb](https://github.com/perfectra1n/gea/commit/4b4f3fb0d37f0fd658fcd7432eb2c368d9a1363b))
* **pr:** never take the base or default branch for a merged pull request's, and keep fork remotes gea did not add ([2fce55b](https://github.com/perfectra1n/gea/commit/2fce55bc3c7ca135b079701b63cf6833c2ce4ac8))
* **project:** build the missing-board hint with the shared command builder ([e9f091f](https://github.com/perfectra1n/gea/commit/e9f091f7fee6f372040367b8178d6cf7112e4817))
* **pr:** pr backport --keep records the pull request's repository and instance, and --continue reads it there ([5ecdc73](https://github.com/perfectra1n/gea/commit/5ecdc739b2dec9c2d6db76b67066800731c9b681))
* **pr:** pr backport ignores untracked files, and its retry command keeps -R, -m and --keep, shell-quoted ([4668063](https://github.com/perfectra1n/gea/commit/46680632ea697b921457c9eb0c5a8939182f80e3))
* **pr:** pr backport keeps a branch for --continue only when it is this backport ([f6579a5](https://github.com/perfectra1n/gea/commit/f6579a5e4bf8427266cd69e801b6bc82de2e0fdf))
* **pr:** pr backport names the command that backports the failed targets again ([8580de3](https://github.com/perfectra1n/gea/commit/8580de3058b0428710edea397b66350894cfaf67))
* **pr:** pr backport walks past a merge inside the pull request, and refuses a walk cut short ([2b84457](https://github.com/perfectra1n/gea/commit/2b84457faa438ec23fcb63e0f55b946b29e59c05))
* **pr:** pr backport's retry command keeps --host ([19f0459](https://github.com/perfectra1n/gea/commit/19f0459cd95732452f626b65874ea2e59d5515fe))
* **pr:** pr backport's retry command reaches the pull request's repository, named by URL too ([4b3f43c](https://github.com/perfectra1n/gea/commit/4b3f43cf9e39dc87694be0ff44c7ef84bbe81d5f))
* **pr:** pr checkout --worktree leaves this checkout on its own branch ([9255356](https://github.com/perfectra1n/gea/commit/9255356f77921d8a7e50f773d9dbcf8ac7955e88))
* **pr:** pr checkout -f on the current branch refuses untracked files reset --hard could overwrite ([7d85b5a](https://github.com/perfectra1n/gea/commit/7d85b5a44912702e0dc66baa3f39722d336666a5))
* **pr:** pr checkout on a branch already at the head succeeds, and only tracked changes block it ([1e00551](https://github.com/perfectra1n/gea/commit/1e00551aed6a40f34ffae333583ca10282af08f0))
* **pr:** pr checkout refuses to overwrite an ignored file the pull request tracks ([6282b3d](https://github.com/perfectra1n/gea/commit/6282b3d1cc5da063809f3cfed1cee1bc94a60138))
* **pr:** pr clean checks a protected head for moves and use before keeping only the server branch, and its hints carry --host ([a51e749](https://github.com/perfectra1n/gea/commit/a51e749850f1723ffbccf747e148008975f19778))
* **pr:** pr clean checks the server branch before deleting anything, and keeps one an open pull request into the parent uses ([f2a37b4](https://github.com/perfectra1n/gea/commit/f2a37b404f0089483bbfd0a59f7cef067b956840))
* **pr:** pr clean deletes what it just inspected, keeps a rule-protected head and a fork branch another pull request comes from, and says how to free a branch in use ([5987b9c](https://github.com/perfectra1n/gea/commit/5987b9c8d686aaff561f4fadef8f529b32a3d83b))
* **pr:** pr clean fast-forwards the base to the commit it fetched ([23b894c](https://github.com/perfectra1n/gea/commit/23b894cf77f2b93121bb0ad7cb82771e86c8dd80))
* **pr:** pr clean refuses an open draft and keeps a head branch open pull requests are based on ([04b10a2](https://github.com/perfectra1n/gea/commit/04b10a23f58aba0bc8954f24d6404a2c161f023a))
* **pr:** pr clean still cleans up locally under a protected head, refuses for a fork branch only when it would take one, and says when the server changed mid-way ([0b25e45](https://github.com/perfectra1n/gea/commit/0b25e450517748b28d3166a461a48d4ebfafed95))
* **pr:** pr clean's in-use and protection hints reach the repository and do not advise a retarget a protection rule makes pointless ([7149cdf](https://github.com/perfectra1n/gea/commit/7149cdfdca46a39a56e97326781f7c19e064a3ec))
* **pr:** pr edit's review requests are steps after the edit, resolved before it ([d368563](https://github.com/perfectra1n/gea/commit/d368563226e756f5c4f6c9d6f741d4147ac8bc09))
* **pr:** pr list --local counts an open draft as open when it matches branches ([7fb56f1](https://github.com/perfectra1n/gea/commit/7fb56f16ce9b6913e2157ac136cfb65b60cb3e0b))
* **pr:** pr list --local matches open pull requests before closed ones, by name then by commit ([9dcaa18](https://github.com/perfectra1n/gea/commit/9dcaa186dff9c9b941b16ce90880ad84609b1f9c))
* **pr:** pr merge -e cancels on an emptied buffer and leaves an untouched subject to Gitea ([301578b](https://github.com/perfectra1n/gea/commit/301578b6a1d1a9e60d8aeb2f23f69de1928abeea))
* **pr:** pr merge's draft note names pr ready with --host and -R, and pr checkout's dirty-tree refusal names no bare command ([eae1e6e](https://github.com/perfectra1n/gea/commit/eae1e6e1e226f171b92728a77442403d789652f8))
* **pr:** pr merge's ready and auto-merge hints name --host and -R through the shared command builder ([a0e1dac](https://github.com/perfectra1n/gea/commit/a0e1dac780521788829b5ecacd42e34ae1d5f81e))
* **pr:** pr pin of a pinned pull request says where it already is, not that it pinned it ([9afe99c](https://github.com/perfectra1n/gea/commit/9afe99c2cbc657e004c3e3b2ddfa5e2c8fab0e7d))
* **pr:** pr review --in-editor posts against the head it showed ([d9f1fd6](https://github.com/perfectra1n/gea/commit/d9f1fd6639ddd8f9ce346197a9fd2f3cef9dd9ea))
* **pr:** pr review --in-editor refuses --commit ([8149097](https://github.com/perfectra1n/gea/commit/8149097677fb987d22bd2fb3bdef01d0ceb65b95))
* **pr:** pr unpin of a pull request that is not pinned does not print that it unpinned it ([45e7a41](https://github.com/perfectra1n/gea/commit/45e7a417bed74cbee1ce3786a5bd3d202458fc10))
* **pr:** pr update-branch says the checkout is behind only in a clone of the head's repository ([0d33888](https://github.com/perfectra1n/gea/commit/0d3388856f4c2d529d95757836d744a12128227c))
* **pr:** pr update-branch says the checkout is behind only on the head branch itself ([511c948](https://github.com/perfectra1n/gea/commit/511c94887458431c134ffd4024cf23cbc686ac31))
* **pr:** pr update-branch takes a tracked branch for the head only on the head repository's remote ([2badef5](https://github.com/perfectra1n/gea/commit/2badef59faed4e6af7c2ee0ac39d7d60559345ee))
* **pr:** read each quoted path of a diff header through git's unquoting ([8ecc477](https://github.com/perfectra1n/gea/commit/8ecc477ca0e8f8bfb7a0ccb921106773d30fae45))
* **pr:** read git's C-quoted paths in an editor review's diff ([9a68ba7](https://github.com/perfectra1n/gea/commit/9a68ba7fe44026cf47e1493370c901c216467bb2))
* **pr:** refuse a bad review id or commit as gea's own usage error, and defang a review's commit and URL ([2f089b9](https://github.com/perfectra1n/gea/commit/2f089b9f9ad61fd6d7d729db4b0e539fcaa2b00a))
* **pr:** refuse a merge message for a style that writes no merge commit, and warn about a draft before the editor opens ([85608cc](https://github.com/perfectra1n/gea/commit/85608ccd9bbc647ccb710098cd7073ef1a3583d1))
* **pr:** refuse pr merge -e on a draft before the editor opens ([9fa0174](https://github.com/perfectra1n/gea/commit/9fa01744329a1e4c188af8fda830f2c39b364a19))
* **pr:** review hints carry --host and -R, and a missing review is named by its id alone ([cfa6f9d](https://github.com/perfectra1n/gea/commit/cfa6f9d5e944ec86638330461df94b3374f38ca6))
* **pr:** take exactly one trailing tab off a diff's ---/+++ path before unquoting it ([f36662a](https://github.com/perfectra1n/gea/commit/f36662abcfdf6ee9bf1a9fba554eebeeca7b8bbd))
* **pr:** take the tab git ends a ---/+++ path with off before reading it ([6ba00b4](https://github.com/perfectra1n/gea/commit/6ba00b48acf960f1c9832d8a788c163d51e386c1))
* **pr:** tell a diverged checked-out branch from a dirty one before merging ([ae7573a](https://github.com/perfectra1n/gea/commit/ae7573a0330cfc596d13d879e8b1fa5af199091f))
* **pr:** the checkout retry, the AGit milestone note, the threads ids hint and the manual-merge branch deletion name --host and -R ([1194ba7](https://github.com/perfectra1n/gea/commit/1194ba73abaec3e915b9fd6d4b5c19a7fde1cf21))
* **repo:** ask about the owner's kind only for an owner named by login ([c9dc73c](https://github.com/perfectra1n/gea/commit/c9dc73c3255697b40545ebfc18db2a78eba576be))
* **repo:** check repo edit's merge styles against what the edit itself changes ([518e825](https://github.com/perfectra1n/gea/commit/518e82522f607c696c9c564dd0a00610a306e216))
* **repo:** keep gh's --source and --public on repo list, with --no-mirrors and --visibility for the narrower filters ([4fc3840](https://github.com/perfectra1n/gea/commit/4fc38401e8a844b25b6e9d5719f1f78509a00180))
* **repo:** repo sync names the files in the way of its fast-forward, and -f moves the branch without reset --hard ([bc64777](https://github.com/perfectra1n/gea/commit/bc64777b68fdebd67c161e0018310de92431beed))
* **run:** --commit and --expect-head take a checkout's revision syntax, refused unsent where no checkout resolves it ([3b4d65f](https://github.com/perfectra1n/gea/commit/3b4d65f6764a360b0fccffe4de6367997ed7ec00))
* **run:** a follow stopped by a rerun job names the command that follows again with the same --timestamps, -i and --timeout ([74aceba](https://github.com/perfectra1n/gea/commit/74aceba372c807cf568146eb938294af1f1459aa))
* **run:** a followed log that reads as missing for a poll is read again before it counts as replaced ([650091b](https://github.com/perfectra1n/gea/commit/650091bbde310b7191deeac8fe8ca850f76751dc))
* **run:** a job that ran is never noted as never started because its first log read was a 404 ([054e3f1](https://github.com/perfectra1n/gea/commit/054e3f14c127dfb338da1cae861c13b908f58122))
* **run:** a run with no creation time is outside a --since or --until window ([aa276c9](https://github.com/perfectra1n/gea/commit/aa276c9bcb209789d1abf9965e33902d84bd1197))
* **run:** a timed-out watch resumes guarding the commit it resolved, and a head mismatch suggests the whole id ([87b04a1](https://github.com/perfectra1n/gea/commit/87b04a174d1bc7feac03ca6baf36f15e2c91472a))
* **run:** a watch gives the queued-jobs read its own outage grace ([ee91a71](https://github.com/perfectra1n/gea/commit/ee91a71c67cbc1f4684635390144b634b73bd085))
* **run:** a watch rides out a failed read of a queued run's jobs ([85040f0](https://github.com/perfectra1n/gea/commit/85040f0bd81d8f7c7088164f4e233c75f649c2a5))
* **run:** artifacts and archive entries collide as the file system compares names, and a failing jobs read gives up the queued diagnosis rather than the watch ([cc7394a](https://github.com/perfectra1n/gea/commit/cc7394aae975996127e6bf20c0da0526efa108cb))
* **run:** find an archive's repeated path in one pass, ignoring case where the file system does ([27ca7be](https://github.com/perfectra1n/gea/commit/27ca7be56d0af4565b57f999e52b895c82a13c2d))
* **run:** keep a followed job's tail, page artifacts, check every conflict before unpacking, defang server text in notes ([cc2cb57](https://github.com/perfectra1n/gea/commit/cc2cb57e8e42b0b566c1f13ed7b43bbd5e406c62))
* **run:** keep a malformed revision's own refusal, and document revision() taking a LocalRev ([a55a9eb](https://github.com/perfectra1n/gea/commit/a55a9eb7de406e31f816f143e326c299de2aeac9))
* **run:** make -D only right before the first artifact is spooled, and take it away when the download is refused ([8c6753b](https://github.com/perfectra1n/gea/commit/8c6753bbfa43ad7dbd7187a5863f78afc8b927d8))
* **runner:** a delete never acts on a skipped name check, and the skipped-check warning reads as one line ([73aadd9](https://github.com/perfectra1n/gea/commit/73aadd9d14ba1ded2e6464a69631799ae19357f8))
* **runner:** defang the runner name in the delete prompt, and document admin runner list's columns ([03011bb](https://github.com/perfectra1n/gea/commit/03011bb117b77c90eb87b81c1a737cd63fa80094))
* **runner:** digits that are one runner's id and another's name are refused, id: and name: say which, and same-named runners are told apart by id, not by a rename Gitea cannot do ([cf08e29](https://github.com/perfectra1n/gea/commit/cf08e293eeebf4be51c8479682abf74a1149cf20))
* **runner:** only bare digits read as an id, matched as a name as typed, and an id is used when the name check cannot be made ([763a8df](https://github.com/perfectra1n/gea/commit/763a8df6db26452979cb45bfaadf7372880fa9b0))
* **runner:** runner list and admin runner list take --page ([5448d34](https://github.com/perfectra1n/gea/commit/5448d34ead9f2466ae484db31106262a0a810b5f))
* **runner:** say no runner is registered only when no filter emptied the list ([dab29b1](https://github.com/perfectra1n/gea/commit/dab29b1f9515d0392c76c3e21889fcaf5400831f))
* **runner:** walk every page of runners, defang runner names in notes, and name the failed jobs after workflow run --follow ([6c09e7c](https://github.com/perfectra1n/gea/commit/6c09e7c800b288380e06d0d38a6c17cfd32405fc))
* **run:** on macOS, download names collide when they differ only in Unicode normalisation ([186509b](https://github.com/perfectra1n/gea/commit/186509bd021a69f9b97a66e4f8c6fce23e528db9))
* **run:** print every resume and follow-up command through the shared builder, so it names the host ([79d4642](https://github.com/perfectra1n/gea/commit/79d464240dab20750cb14cbb80d88ea82609ba98))
* **run:** read every page of runners for the diagnosis, plan every artifact before unpacking, and keep a bare stamp's line ending ([c891f39](https://github.com/perfectra1n/gea/commit/c891f392a0057ac3dbf9b4a0314eba1edd77faad))
* **run:** rebuild the resume hint of a timed-out wait from the flags it was given ([763ae90](https://github.com/perfectra1n/gea/commit/763ae90eda191ab220b4656cf48bef2965a1926c))
* **run:** refuse an archive that holds one path twice ([b8aab6b](https://github.com/perfectra1n/gea/commit/b8aab6bf104a250095fe13c3da93d3cde8a6d04e))
* **run:** refuse an unpack a file or directory would block before writing, and count a repeated -n once ([475481c](https://github.com/perfectra1n/gea/commit/475481c1f5fc50deeee809580c9097c7d7ac91b5))
* **run:** run download --skip-existing says there was nothing to download when every file of an artifact was already there ([da0a8f3](https://github.com/perfectra1n/gea/commit/da0a8f399004ff8acef4b3ec674cda96b398abf7))
* **run:** run list --until is exclusive, as times list --until is, and its help says a date means its start ([a359788](https://github.com/perfectra1n/gea/commit/a3597883ae87d4a7ead097aba143bad94a92de03))
* **run:** run list --until keeps the whole day a bare date names, as times list --until does ([574ce1d](https://github.com/perfectra1n/gea/commit/574ce1d4c98c08189a47ce284fb78b9fabb39de2))
* **run:** run runners and run artifacts take --page ([eb2fa3e](https://github.com/perfectra1n/gea/commit/eb2fa3e41bc6c41f34d9fbae8c17119246823e65))
* **run:** spool a downloaded artifact in the destination directory, not the system's temporary one ([3eb7773](https://github.com/perfectra1n/gea/commit/3eb7773be15fa33be75218ca60ce7948c4d400a4))
* **run:** spool each artifact to disk, refuse two artifacts writing one path, and download a repeated -n once ([a7a38ec](https://github.com/perfectra1n/gea/commit/a7a38ec9c38b99d0d6706ca93be42236d2df4a2b))
* **run:** the picker's refusal, the queued-runs and Actions-disabled notes, and the log-shaping refusal name the host ([e19381a](https://github.com/perfectra1n/gea/commit/e19381ad78765744e12409f786d3c27bbc0b56b8))
* **secret:** a malformed --env-file line never echoes the value text ([9869d2b](https://github.com/perfectra1n/gea/commit/9869d2b49f27a76cc1ae83d698544a63e7e45358))
* **secret:** an --env-file comment or export may follow a tab ([f6105bb](https://github.com/perfectra1n/gea/commit/f6105bbeb180e2f2adc3849384bc72e41a9ab56f))
* **secret:** an --env-file line whose name is not one is refused by its line alone, never echoing text that may be its value ([b48e16a](https://github.com/perfectra1n/gea/commit/b48e16a16606a1b6fdf2a1d1e8c95a2e947fc577))
* **secret:** an --env-file saved with a byte-order mark keeps its first name ([9cdf063](https://github.com/perfectra1n/gea/commit/9cdf063739b9859c5a32d46399cf508bc61c6699))
* **secret:** an --env-file value that is only a comment is empty, and document a user secret's cleared description ([57c9138](https://github.com/perfectra1n/gea/commit/57c9138f2202161ecbdae344c42cbe72134d91c4))
* **secret:** refuse empty --env-file values by line, and set a repeated name once to its last value ([eb6ecbf](https://github.com/perfectra1n/gea/commit/eb6ecbfa745ab54f25baaac567782cf351eb884a))
* **secret:** say when a description will be cleared because it cannot be read ([33764d3](https://github.com/perfectra1n/gea/commit/33764d359b8690f64049afd71bcb7cb056cba6c5))
* **secret:** the unreadable-descriptions warning speaks of existing secrets ([4f99876](https://github.com/perfectra1n/gea/commit/4f99876c597ab50308e72f79b8d6754e26291731))
* **support:** a comma inside a glob class does not split brace alternatives ([c4ec484](https://github.com/perfectra1n/gea/commit/c4ec4847b5f2e1c442c1b05d2bb0dbeff454cfce))
* **support:** an escaped '-' in a glob class is a member, and a context's '**/' needs its '/' as in Gitea ([4bb9862](https://github.com/perfectra1n/gea/commit/4bb9862c3972e9c98e142fb7d6644c9745dfc814))
* **transfer:** print a downloaded file's name defanged in every message ([29fc6ac](https://github.com/perfectra1n/gea/commit/29fc6ac676bee56eb5303113e6a429283b55a853))
* **variable:** create a variable only when its read says it is not there ([335752d](https://github.com/perfectra1n/gea/commit/335752d315e1f283f255f9230b79c484914f7801))
* **workflow,runner:** --follow ends on a run that finished before any job showed, defang ambiguous workflow names, and name the host and ref in the remaining hints ([390b5a2](https://github.com/perfectra1n/gea/commit/390b5a2c9361090d187bf360d4617727c4aee9a1))
* **workflow,runner:** name the host in every command workflow run prints, and build hand-made routes through the fallible encoders ([dd5080b](https://github.com/perfectra1n/gea/commit/dd5080bd9c784037591b4d10fb4742d85d4412b0))
* **workflow:** a bare default: with nothing below it declares no default, so a required input without one is asked for ([c75a618](https://github.com/perfectra1n/gea/commit/c75a618153fe1d587769e79efbc57d6713f1a727))
* **workflow:** a block scalar's text is never read as keys, and a quote left open is an unread default ([a96a441](https://github.com/perfectra1n/gea/commit/a96a441ba90e91ecc5e8b15e05060b361eb628fd))
* **workflow:** a started run with no id warns instead of failing, defang the dispatch summary, and list runners through one paged route ([823f5bd](https://github.com/perfectra1n/gea/commit/823f5bd3db538e1503f9de6392047293b3754abe))
* **workflow:** an input prompt starts on the default the workflow declares ([0fc4223](https://github.com/perfectra1n/gea/commit/0fc4223c913601174ceaa3f61e15e6af1530c6e1))
* **workflow:** an unquoted ~ or null default declares no default ([fafa348](https://github.com/perfectra1n/gea/commit/fafa34867fa7e9d0016c655e12699e4303d07568))
* **workflow:** defang what an input prompt shows, report the followed run on stderr always, and ride out a failed job poll ([ad1132f](https://github.com/perfectra1n/gea/commit/ad1132fa1ebf7d6cadb829a68bbc83bfaaa150b0))
* **workflow:** Enter keeps a default too unruly to pre-fill, and a blip after the logs end does not fail the follow ([06001ea](https://github.com/perfectra1n/gea/commit/06001ea94472d47be3c6f6cabed78052e42e4ae6))
* **workflow:** leave an input whose default cannot be read faithfully to the server, and a required input with a default is not missing ([9b879dc](https://github.com/perfectra1n/gea/commit/9b879dca813ab8b3bb3d04fcd8cb138943f1989c))
* **workflow:** look up, prompt for and check a workflow on the ref it runs on, and resume a timed-out follow with its interval and timeout ([a0df0b7](https://github.com/perfectra1n/gea/commit/a0df0b7f2d34001d41d9b9fdbff750b5c2a07bce))
* **workflow:** never send a default the scanner read: an input with a declared default is left to the server, and a multi-line value is skipped, not read as keys ([1d75fca](https://github.com/perfectra1n/gea/commit/1d75fca1512344df2bd760d68926e4ca518cd5fa))
* **workflow:** never send a display name that matched nothing as a workflow file ([72fecf9](https://github.com/perfectra1n/gea/commit/72fecf9d29b1eb5dbf3dd6b6a840952404525f8b))
* **workflow:** only a .yml or .yaml name is a workflow file, so a display name may hold a slash ([ed08544](https://github.com/perfectra1n/gea/commit/ed08544f5585062cd211fe78645ef02622fd68cf))
* **workflow:** read a refused workflow name by its exit code, not its error kind ([e56267d](https://github.com/perfectra1n/gea/commit/e56267d6ad45ce96972b4380fe326d98d71c29e4))
* **workflow:** the wait for a started run's jobs gives the jobs read and the run read each its own outage grace ([02219f6](https://github.com/perfectra1n/gea/commit/02219f6a338ec9be0d6c2a2691d0966dd9dcecfe))


### Code Refactoring

* **args:** share the mirror interval and clone-address parsing ([8a94509](https://github.com/perfectra1n/gea/commit/8a945096f37382b0e9183ea48809345713fa3776))
* **auth:** one account probe for auth status and doctor ([572bf67](https://github.com/perfectra1n/gea/commit/572bf674db505523262fb312bd8c9874f0809ae3))
* **cli:** count a group that also runs on its own as a leaf ([6b8e64d](https://github.com/perfectra1n/gea/commit/6b8e64d1e3ca3e73c1001bb607bf20637dbd970b))
* **cli:** one entry point that parses and runs a derive-tree command line ([f8f19a0](https://github.com/perfectra1n/gea/commit/f8f19a0fae741efe2423ba2a17d340a67b7a28b4))
* **cli:** one recorder for the steps after a write, repo create's included ([fc788f8](https://github.com/perfectra1n/gea/commit/fc788f8e1b7eafd05b7dd9e79f3545671af2ae94))
* **cli:** quote hint words with the one shell_word ([1d5ae56](https://github.com/perfectra1n/gea/commit/1d5ae569f7357a8deb7b3c3eafb1bd615691cb0b))
* **cli:** read every not-found answer through Error::not_found ([9b1ff67](https://github.com/perfectra1n/gea/commit/9b1ff67f03ede8090d1f6c8085d8396f336f7b39))
* **core:** drop GitCtx::first_commit_message, which nothing calls ([4082fd3](https://github.com/perfectra1n/gea/commit/4082fd301e828f53b2484a1e35c7552296044ac2))
* **core:** one reading of a not-found answer, Error::not_found ([7675517](https://github.com/perfectra1n/gea/commit/76755172f8e29c70242ea8b283b488c8a49c602a))
* **core:** read local branch names with refname:lstrip=2 ([e5a2032](https://github.com/perfectra1n/gea/commit/e5a20328653e502bd6e9bcb36f81f6fbdc091dcb))
* **issue:** box the create and edit arguments the shared fields grow ([e4b2ddc](https://github.com/perfectra1n/gea/commit/e4b2ddc1dd5d8c560d7b2b20ab97026d0e210b38))
* **pr:** build pr hints as structured commands ([167cf6b](https://github.com/perfectra1n/gea/commit/167cf6b8902d8d91196f9814e74ceeefe61cd210))
* **pr:** one cleanup path for merge -d, close -d and clean ([2e22418](https://github.com/perfectra1n/gea/commit/2e224184b6d4dcbe55db47821b9fed44400a2d75))
* **pr:** pr edit's command-line fields in a function of their own ([5cf7f2f](https://github.com/perfectra1n/gea/commit/5cf7f2f314be3653b8f48a17f52ea80f73b53226))
* **pr:** put the Fill flavour above Draft's own doc comment ([8bc8754](https://github.com/perfectra1n/gea/commit/8bc875439cc9faf657d5f7219f11d0af0215dc81))
* **run:** download through the shared transfer module, keeping only ZIP unpacking in support::download ([2a76694](https://github.com/perfectra1n/gea/commit/2a76694ae6637a44342474018a9ed9da76b27ada))
* **runner:** build a runner hint from structured parts, quoting --org as a flag value ([ed32257](https://github.com/perfectra1n/gea/commit/ed322577b847828e1fd9f91e16b9caab780119aa))
* **run:** split gea run into one module per verb ([6526cb6](https://github.com/perfectra1n/gea/commit/6526cb62cb2c6ce7add2c21c469e3ca67c28955d))
* **runtime:** a read-only inspect mode and the source of the selected host ([c330bf9](https://github.com/perfectra1n/gea/commit/c330bf901605ec54a7d3cde7f055790f3a765009))
* **support:** a download destination, progress bar and ZIP unpacking for run download ([24cb1fa](https://github.com/perfectra1n/gea/commit/24cb1fa02fe4609ef42e0eca460a867f22330b22))
* **support:** match globs by hand instead of with globset ([91b2390](https://github.com/perfectra1n/gea/commit/91b2390a1c149abff1c39c85d8d0996a08b0ca18))
* **variable:** one arm for every read that does not say the variable is missing ([f315e42](https://github.com/perfectra1n/gea/commit/f315e4257fef450c19debd7e9474873e85710d28))
* **workflow:** read an input's fields and a value's continuation in their own functions ([982708d](https://github.com/perfectra1n/gea/commit/982708d222984b5700389f14bd2829aad6c27367))


### Documentation

* **cli:** a warning status is failed everywhere, as Gitea combines it ([f1819c7](https://github.com/perfectra1n/gea/commit/f1819c7d80ca71ba117e218630215494bd86c418))
* **cli:** cite how Gitea skips an unreadable required context ([ad0f5ca](https://github.com/perfectra1n/gea/commit/ad0f5ca014c4ce9c5d157bb60b257a9a2196e02d))
* **cli:** describe download -p as a name first, then a glob with classes and braces ([2487b98](https://github.com/perfectra1n/gea/commit/2487b98b37a3999bea00a388e3b8339048f3fd41))
* **cli:** restore pr merge's Strategy doc comment the hint constant split ([d92734a](https://github.com/perfectra1n/gea/commit/d92734a9c2fdea04e63c53636ebc89a607346ea1))
* **cli:** say which no-assignee value pr list --web sends, and for which Gitea ([eaf206b](https://github.com/perfectra1n/gea/commit/eaf206b5bbabb71b86afe1460c525344e43689e6))
* **completion:** dynamic completion and how arguments get their values ([7f8fee3](https://github.com/perfectra1n/gea/commit/7f8fee33a806ec7c4d2e524d7f8b4ba0b665fa42))
* **completion:** scopes, streaming and --static on regeneration ([0b41c50](https://github.com/perfectra1n/gea/commit/0b41c5085e97f09111d587e8c6fe1362375c7cc9))
* config path, --show-source, git_protocol, ssh_host and alias changes ([eb683d2](https://github.com/perfectra1n/gea/commit/eb683d2784c2345d444a6828675fa5fbeb603b36))
* **config:** say that git trusts ca_file alone, where gea adds it to the system's ([9b783f0](https://github.com/perfectra1n/gea/commit/9b783f0443e524545d3194028300c6b588b18193))
* **doctor:** document gea doctor ([7b53b65](https://github.com/perfectra1n/gea/commit/7b53b651465b7122ed7adac6066199262e33c939))
* drop the repeated --dry-run and --page entries ([e50b30b](https://github.com/perfectra1n/gea/commit/e50b30b5c4cdc6d91316be33d9d2ee904bf542bd))
* files written to disk go through support::transfer, and ZIP unpacking through support::download ([5f2101e](https://github.com/perfectra1n/gea/commit/5f2101eb9f20032cc362062b523f58de11e910bc))
* fix the intra-doc links that resolve to nothing or to two items ([6a4bf93](https://github.com/perfectra1n/gea/commit/6a4bf931fec68de85ab78c0f14606f54dcbae318))
* gea runner, workflow lookup by name and --follow, and --env-file ([573a2fb](https://github.com/perfectra1n/gea/commit/573a2fbfedb8bc06e2eae050d808fa2628ba5c99))
* issue timeline takes --page ([cb87533](https://github.com/perfectra1n/gea/commit/cb8753372e60cf55229d23ce12351650eef1496c))
* **issue:** name the due date, boards and dependencies in issue edit's summary ([a583754](https://github.com/perfectra1n/gea/commit/a58375488b224a93deda306e3adaa26350590762))
* number the pull request sections after main's, and drop a doubled pr merge paragraph ([3cd2552](https://github.com/perfectra1n/gea/commit/3cd25525b249b16906a4e664cdcb6730713870c1))
* point the pull requests row at sections 26 and 27 ([2dae993](https://github.com/perfectra1n/gea/commit/2dae993ce76eb57930de3cee43b9face746b1ea6))
* pr clean keeps a head branch that moved, and never deletes the default branch ([21d6d20](https://github.com/perfectra1n/gea/commit/21d6d20d489b37005fb831b2d03bfef31bc8e77a))
* pr clean's branch and remote rules, and pr backport --keep's partial result ([2bde4dd](https://github.com/perfectra1n/gea/commit/2bde4dde4a9b750f25ea0a1fecfdd90c6095d763))
* **pr:** pr checks --watch waits while no check has reported ([df4bab7](https://github.com/perfectra1n/gea/commit/df4bab78b8bb614569c0809aa440f815d102bc74))
* **pr:** pr list --sort's help names Gitea's real default, newest first ([3d8bf97](https://github.com/perfectra1n/gea/commit/3d8bf97c065a6a3e2fd1834521728f88d9756a58))
* resume hints and paging hand-built Actions routes ([9933d81](https://github.com/perfectra1n/gea/commit/9933d81a5c76fcf5f66ddbff9a8f033f92d161f2))
* run cancel, download, log shaping and following, and the helpers behind them ([43a1de6](https://github.com/perfectra1n/gea/commit/43a1de6a7f8c462e6ee49b894cd7bcab5e280fcf))
* the command-building table names the shared helpers added since ([2e35a49](https://github.com/perfectra1n/gea/commit/2e35a493f72f49e1753640d0ee3d3bfc651f814b))
* the new pr verbs and flags, and checks --watch --required before a merge ([06095ef](https://github.com/perfectra1n/gea/commit/06095ef883a72c40892fa9de0fa289ed0d5eaffe))
* the pr list, merge, create, edit and checkout flags ([fb1c148](https://github.com/perfectra1n/gea/commit/fb1c148282b4944acca0be1d43a959af019fe6bf))
* the review verbs, pending reviews and reviewing in your editor ([dd69599](https://github.com/perfectra1n/gea/commit/dd69599520a9aad1c5f07ef46e87f02b0d28f252))
* the run lists that take --page, and a test's doc back on its test ([78aec40](https://github.com/perfectra1n/gea/commit/78aec40f458878ef93bd7b66ffedf1f2021ff313))
* what a redirect off the instance carries, and what becomes of a redirected write ([59a1d98](https://github.com/perfectra1n/gea/commit/59a1d98606eae04d84e3074d57d1f3b958fd1d70))
* why --follow is refused under --dry-run even on a read ([6ba5e0b](https://github.com/perfectra1n/gea/commit/6ba5e0b4cba327417e06b425abf896656139bee1))
* workflow run leaves an input with a default to the server ([602e5d1](https://github.com/perfectra1n/gea/commit/602e5d10ec130d860fb4f90ecfdf7f7ba3f941cb))


### Styles

* **ci:** bind the terminal before shaping the logs ([ffa5f65](https://github.com/perfectra1n/gea/commit/ffa5f656520778de2475659c0a35930ea7bcc1cc))
* **pr:** keep the test module's imports together ([8032f37](https://github.com/perfectra1n/gea/commit/8032f377145f2881cb1c0bb217801af74514d165))


### Tests

* **cli:** a reviewer typed Principal passes the user-valued argument check, as its user half is a UserArg ([cdbff1d](https://github.com/perfectra1n/gea/commit/cdbff1dfd4d4759c4d7714949a1a71619e13d7f8))
* **cli:** a source scan refuses a hand match on the not-found kinds ([6034fb1](https://github.com/perfectra1n/gea/commit/6034fb1029632a99b106812d639b69c76b1964d7))
* **cli:** commit status in a repository that does not exist fails ([4f75f40](https://github.com/perfectra1n/gea/commit/4f75f402571c4c07bde6a742224f193b2d376289))
* **cli:** pr delete with several targets prints one JSON array ([57a7ac6](https://github.com/perfectra1n/gea/commit/57a7ac6eeece7978f59b6523c8d267887acba087))
* **cli:** put issue create's and pr create's test doc comments on their own tests ([318eb0c](https://github.com/perfectra1n/gea/commit/318eb0c696c1661146deb8a1e1beadd19de52b1d))
* **cli:** the not-found scan reads past a test module declared in its own file ([758b357](https://github.com/perfectra1n/gea/commit/758b357b622d911b93d67a777ab3f0c4882b2f1a))
* **cli:** the slow-completion test asserts what was offered, not how long it took ([e4701c8](https://github.com/perfectra1n/gea/commit/e4701c853edb3f7acc33e5da8dfa093a5d153c46))
* **cli:** upgrade tests start the copied binary again while it is busy ([5d4339f](https://github.com/perfectra1n/gea/commit/5d4339f19a29ac4dcf2e7b19d7029ef21325ce9e))
* **completion:** complete every leaf across threads, inside the lookup deadline ([8426b42](https://github.com/perfectra1n/gea/commit/8426b4242cac961759cc137450877ed568871694))
* **issue:** pin what several targets print when a dry run withholds a write or the array cannot be written ([3bf43c2](https://github.com/perfectra1n/gea/commit/3bf43c25544290f32576137120ccd4493e739676))
* **itest:** drive checks --required/--watch, diff filters, update-branch, list --local, clean and backport against a real Gitea ([1706ae1](https://github.com/perfectra1n/gea/commit/1706ae1ed5089e29c04d52c1ba87883f501b4c1a))
* **itest:** drive run cancel, watch, logs --follow, --tail and --timestamps against a real runner ([1354a9c](https://github.com/perfectra1n/gea/commit/1354a9c71059e15c8ab55442fbd19194936e05e0))
* **itest:** drive the pr list, create, edit and merge flags against a real Gitea ([c1166f5](https://github.com/perfectra1n/gea/commit/c1166f5715966bbe9d1c587e36f1e147a0522ef8))
* **itest:** drive the review lifecycle and the editor review against a real Gitea ([c0087ef](https://github.com/perfectra1n/gea/commit/c0087ef9ff935c05172b864fb0d125d921e0bafc))
* **itest:** give the board-flags test a title no concurrent test creates ([d511b0c](https://github.com/perfectra1n/gea/commit/d511b0c29fd16025fafcea9feaa3758af7ad0876))
* **itest:** read a job's tail under its header ([070fbf2](https://github.com/perfectra1n/gea/commit/070fbf2c3808a05eab92819c7b8933e3c56dae21))
* **itest:** run view's live test waits for every job marker it reads ([f98af15](https://github.com/perfectra1n/gea/commit/f98af15f540b594aff787973e08b1e67d0233ec1))
* **itest:** wait for commit statuses and job logs before reading them ([eebf5b5](https://github.com/perfectra1n/gea/commit/eebf5b54bee9e5807a62a9e8b36ce6bfe2386861))


### Build System

* optimise clap_builder in the dev profile ([42032cf](https://github.com/perfectra1n/gea/commit/42032cf193980fec351cb70d400e2ac0b78101b6))
* raise the binary size budget for the issue, pull request and milestone porcelain ([358ec0b](https://github.com/perfectra1n/gea/commit/358ec0b6298c3d0391677fa6ce25b4342afb2d5a))
* raise the binary size budget for the pull request porcelain ([8cbef4a](https://github.com/perfectra1n/gea/commit/8cbef4ac60d2417eb761307e21dd52a26f2b3ac3))
* the docs gate checks every crate's intra-doc links ([e7ac150](https://github.com/perfectra1n/gea/commit/e7ac150b4aafd472c9ec6c4ee492d8a63ec228cd))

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
