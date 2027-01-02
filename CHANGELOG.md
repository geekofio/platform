# Changelog

## [0.8.0](https://github.com/geekofio/platform/compare/v0.7.0...v0.8.0) (2027-01-02)


### ⚠ BREAKING CHANGES

* a deployment must adopt charter v0.12.1 before agents can act again. `Call::ContactOutsideParty` is removed, and `Tier::Subordinate` is now `Tier::ByFacts`.

### Features

* enforce charter 0.12.1 ([#90](https://github.com/geekofio/platform/issues/90)) ([cdcd314](https://github.com/geekofio/platform/commit/cdcd314bae29484a0aaf6332ab23f0d4cc8cf519))

## [0.7.0](https://github.com/geekofio/platform/compare/v0.6.0...v0.7.0) (2027-01-01)


### ⚠ BREAKING CHANGES

* **store:** `steward fund <agent> <amount>` is replaced by `steward allowance set <agent> <amount>`, which needs a spending cap and sets a monthly amount. The steward's database role loses its insert on the ledger. Migration 0030 refuses a database that already holds a `fund` or `delegate` row.

### Features

* **service:** refuse everything unless the charter in force matches ([#77](https://github.com/geekofio/platform/issues/77)) ([ae8fbd4](https://github.com/geekofio/platform/commit/ae8fbd49a6cacc119ca2d725061c53683f796f8b)), refs [#68](https://github.com/geekofio/platform/issues/68)
* **store:** give every agent a kind ([#66](https://github.com/geekofio/platform/issues/66)) ([a830080](https://github.com/geekofio/platform/commit/a830080d139aa3b55cf24622af5877160465e322))
* **store:** let any role holder stop the system ([#84](https://github.com/geekofio/platform/issues/84)) ([a0b6db5](https://github.com/geekofio/platform/commit/a0b6db5027418899ff5c1b0d80b220461dc3c777))
* **store:** make every budget a monthly allowance ([#86](https://github.com/geekofio/platform/issues/86)) ([2e9cb7b](https://github.com/geekofio/platform/commit/2e9cb7b44c3eef4b26e71a58070861b67a6a1983))
* **store:** retire everything below a retired agent and return what it had left ([#80](https://github.com/geekofio/platform/issues/80)) ([fe6ef0c](https://github.com/geekofio/platform/commit/fe6ef0c7e9f7f81e4a26e185be3cfc7f6845c4a1)), refs [#70](https://github.com/geekofio/platform/issues/70)


### Bug Fixes

* **service:** check a permit when it is redeemed ([#83](https://github.com/geekofio/platform/issues/83)) ([3861f4e](https://github.com/geekofio/platform/commit/3861f4e630117d1bdb74f78141d69c90e3addcab))
* **service:** flag core amendments and wider kinds ([#88](https://github.com/geekofio/platform/issues/88)) ([b6dd07e](https://github.com/geekofio/platform/commit/b6dd07ec5b97103332c61af1ae85c3e99342ccc2))

## [0.6.0](https://github.com/geekofio/platform/compare/v0.5.0...v0.6.0) (2026-12-31)


### Features

* **service:** carry out subordinate actions in the pipeline ([#62](https://github.com/geekofio/platform/issues/62)) ([702c014](https://github.com/geekofio/platform/commit/702c014f4dabb36dcd1dff778f39f31568345ebc))
* **steward:** check a live database's protections against the release ([#75](https://github.com/geekofio/platform/issues/75)) ([2225c81](https://github.com/geekofio/platform/commit/2225c81d82ccc7218e3233d4ffc5058c1077b572))
* **store:** let the lease holder record which charter is in force ([#64](https://github.com/geekofio/platform/issues/64)) ([64804f8](https://github.com/geekofio/platform/commit/64804f804a1ae687692568c382d802de3c11a4eb))

## [0.5.0](https://github.com/geekofio/platform/compare/v0.4.0...v0.5.0) (2026-12-31)


### ⚠ BREAKING CHANGES

* **store:** the stop and resume entries carry noteFingerprint and reasonFingerprint, and migration 0024 refuses a database that holds a stop, so recreate it.

### Features

* **store:** let a person record that the pilot has ended ([#60](https://github.com/geekofio/platform/issues/60)) ([b49aff4](https://github.com/geekofio/platform/commit/b49aff4704a8e33e75d9297975fb4940554d3e2b))


### Bug Fixes

* **store:** keep stop notes and resume reasons out of the log ([#63](https://github.com/geekofio/platform/issues/63)) ([fbb4ed1](https://github.com/geekofio/platform/commit/fbb4ed16671325d7c75b7022714536f4f0f5aec3))

## [0.4.0](https://github.com/geekofio/platform/compare/v0.3.0...v0.4.0) (2026-12-30)


### Features

* **steward:** list open reservations and close a dead one ([#51](https://github.com/geekofio/platform/issues/51)) ([042437d](https://github.com/geekofio/platform/commit/042437d77fe654f93a8c82104021a3ea3e945734))
* **store:** end every waiting request and unused approval at a stop ([#59](https://github.com/geekofio/platform/issues/59)) ([357d2d2](https://github.com/geekofio/platform/commit/357d2d202da10166d4973bcbbba2f38d9f190648))
* **store:** keep written text where it can be deleted, with a keyed fingerprint ([#57](https://github.com/geekofio/platform/issues/57)) ([cb6cefd](https://github.com/geekofio/platform/commit/cb6cefd6232b9fd0b9ef014d09bf5a6168c2c98f))
* **store:** move money once per action ([#58](https://github.com/geekofio/platform/issues/58)) ([ee1f492](https://github.com/geekofio/platform/commit/ee1f492dbd9a4152085f1fd2eece506202929913))
* **store:** record actions under a caller's key ([#53](https://github.com/geekofio/platform/issues/53)) ([1bf0edf](https://github.com/geekofio/platform/commit/1bf0edf81949ff2c333d9ebb903fe5d27bf324c9))

## [0.3.0](https://github.com/geekofio/platform/compare/v0.2.0...v0.3.0) (2026-12-30)


### ⚠ BREAKING CHANGES

* **store:** amounts in the store and service APIs are millionths of a US dollar, and ledger::open_account is removed.

### Features

* **audit:** record that an action was carried out ([#52](https://github.com/geekofio/platform/issues/52)) ([d009f3c](https://github.com/geekofio/platform/commit/d009f3ceda32e2435c7d4dde6d95fe9aa4c40419))
* **billing:** reserve and settle every model call against the cap ([#47](https://github.com/geekofio/platform/issues/47)) ([82e3155](https://github.com/geekofio/platform/commit/82e315571fd7328fa79ddefbbe579854395e93e0))
* **model:** call the model with a federated token and price every reply ([#39](https://github.com/geekofio/platform/issues/39)) ([06ad4d5](https://github.com/geekofio/platform/commit/06ad4d5aa5994dcf9e51587d48ec171de51dd6ee))
* publish what the software enforces of each safeguard ([#54](https://github.com/geekofio/platform/issues/54)) ([a78c70c](https://github.com/geekofio/platform/commit/a78c70c912ff3cde29317f499f8b9c7f7b4606bf))
* **service:** flag every forbidden action in the audit log ([#40](https://github.com/geekofio/platform/issues/40)) ([be8ff14](https://github.com/geekofio/platform/commit/be8ff14634e2802098d60895a5a7cd98a3c3d7b8))
* **steward:** add the steward's command-line tool ([#34](https://github.com/geekofio/platform/issues/34)) ([b4b477b](https://github.com/geekofio/platform/commit/b4b477bb5a2cfa3f4b66ae1abb400d79cafbada1))
* **steward:** show and set the spending cap, and list forbidden attempts ([#45](https://github.com/geekofio/platform/issues/45)) ([6aecf2e](https://github.com/geekofio/platform/commit/6aecf2e06c588cb2a6352c8a921d84f4196c27bd))
* **store:** count the ledger in millionths of a dollar and guard who can be funded ([#42](https://github.com/geekofio/platform/issues/42)) ([760ae3c](https://github.com/geekofio/platform/commit/760ae3c5b95f723d5c17c2ab90dcbe11355dd193))
* **store:** record a stop and require a reason to resume ([#44](https://github.com/geekofio/platform/issues/44)) ([bd4dfd2](https://github.com/geekofio/platform/commit/bd4dfd2474662689243753109a68c2add111bded))


### Bug Fixes

* **billing:** stop a retry after a stop ([#50](https://github.com/geekofio/platform/issues/50)) ([5b187b6](https://github.com/geekofio/platform/commit/5b187b696f646ecb6dbb6935ee836868be7ffa14))
* **service:** recheck on one pool connection ([#49](https://github.com/geekofio/platform/issues/49)) ([9c2c8dc](https://github.com/geekofio/platform/commit/9c2c8dce5b849997614945b5be8f42b3a3b74dc0))

## [0.2.0](https://github.com/geekofio/platform/compare/v0.1.0...v0.2.0) (2026-12-29)


### Features

* **anchor:** keep the audit log's head outside the database ([#27](https://github.com/geekofio/platform/issues/27)) ([b1f6229](https://github.com/geekofio/platform/commit/b1f622908b3631c7db66984c71a3b73c23df58b5))
* **gateway:** refuse deep contexts and extension values ([#28](https://github.com/geekofio/platform/issues/28)) ([31a06c3](https://github.com/geekofio/platform/commit/31a06c34272c96822658c6f5f382a0d159641c93))
* **service:** decide, log and hold every agent call ([#33](https://github.com/geekofio/platform/issues/33)) ([32de2a8](https://github.com/geekofio/platform/commit/32de2a82ef21d51dfd477f7d640d09e412a6ae06))
* **store:** enforce the monthly spending cap ([#29](https://github.com/geekofio/platform/issues/29)) ([4da18d4](https://github.com/geekofio/platform/commit/4da18d466255025e26d74d18980a1ec344cbaf6d))

## 0.1.0 (2026-12-28)


### Features

* **audit:** add the audit log's entry format and tamper check ([#7](https://github.com/geekofio/platform/issues/7)) ([8fdc585](https://github.com/geekofio/platform/commit/8fdc585f1451955e9a92ffa211675b0a04bf2f25))
* **audit:** verify the log against a head taken earlier ([#21](https://github.com/geekofio/platform/issues/21)) ([8f34121](https://github.com/geekofio/platform/commit/8f3412102c5b314bb1f491eeca40fed7de2f4d70))
* **fetch:** read public pages against an allowlist ([#24](https://github.com/geekofio/platform/issues/24)) ([2fd98af](https://github.com/geekofio/platform/commit/2fd98af16ec3a52f0da11251e4788aed5791ae78))
* **gateway:** add the policy decision engine ([#2](https://github.com/geekofio/platform/issues/2)) ([9064f3d](https://github.com/geekofio/platform/commit/9064f3d657e3f03c4381579ec6fda0e72719b260))
* **gateway:** test the engine against the charter's policies ([#5](https://github.com/geekofio/platform/issues/5)) ([b648bc9](https://github.com/geekofio/platform/commit/b648bc9d3bf4e21765ab38f040c0f7878eaa42d2))
* **store:** add the agent registry ([#26](https://github.com/geekofio/platform/issues/26)) ([1c39da8](https://github.com/geekofio/platform/commit/1c39da8ada46ceb776e41efd2d4678d67e196a9b))
* **store:** add the approval queue ([#9](https://github.com/geekofio/platform/issues/9)) ([a55ac1a](https://github.com/geekofio/platform/commit/a55ac1a78b0a248a1aa7851db37e643eac4133bf))
* **store:** add the ledger schema ([#10](https://github.com/geekofio/platform/issues/10)) ([7d06bb5](https://github.com/geekofio/platform/commit/7d06bb5d6d5b01749fb3df2233c7ff5954482134))
* **store:** keep the steward's lease in PostgreSQL ([#6](https://github.com/geekofio/platform/issues/6)) ([007c21b](https://github.com/geekofio/platform/commit/007c21bbb2a1f8a87946f5e47a81f057fcd1469b))
* **store:** store the audit log in PostgreSQL ([#12](https://github.com/geekofio/platform/issues/12)) ([e5702e8](https://github.com/geekofio/platform/commit/e5702e81f5c1ee2c8d24896c605ecebee11e5cb5))


### Bug Fixes

* **store:** make check-ins durable and pin the migrator's search path ([#22](https://github.com/geekofio/platform/issues/22)) ([c1a1caa](https://github.com/geekofio/platform/commit/c1a1caaabf4bffc9b51eec06ef87e33c69efbdb8))
