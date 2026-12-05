# Arinsal — роадмап виконання

2026-09-25 · еталон: Erlang/OTP 29.1.1 + Elixir 1.20.4-otp-29 · на основі [`plan.md`](plan.md) і [`mnesia.md`](mnesia.md)

Цей документ — робочий план: що за чим робимо, що можна віддавати саб-агентам паралельно, які рішення вже прийняті і якими бібліотеками користуємось. `plan.md` залишається документом «навіщо і що»; тут — «як і в якому порядку».

## 1. Що змінилось після перевірки фактів

Під час розбору `plan.md` перевірив цифри і припущення в `ref/otp` і на цій машині. Кілька речей у плані треба виправити, бо вони впливають на порядок робіт.

| # | У плані | Насправді | Що робимо |
| --- | --- | --- | --- |
| 1 | Версія: гілка `maint-29` | Найновіші стабільні версії в asdf: **Erlang 29.1.1** (тег `OTP-29.1.1`, 21.09.2026, ERTS 17.1) і **Elixir 1.20.4-otp-29** | Фіксуємо цю пару як єдиний еталон (§1.1). Оновлення на 29.x — окрема задача з перегенерацією |
| 2 | 193 опкоди | В OTP-29.1.1 їх **191** (186–191 — нативні записи, нові в OTP 29). 192–193 є тільки в `master` | Enum з 191 опкоду; нативні записи (`RECORD_SUBTAG`) входять в етап 1 |
| 3 | 546 BIF | У `bif.tab` OTP-29.1.1 **553** записи (`bif`/`ubif`/`hbif`/`gcbif`) | Таблиця генерується, число неважливе |
| 4 | PCRE → крейт `pcre2` | OTP 29 має **власну пропатчену PCRE2** (`erts/emulator/pcre`) з поверненням керування на довгих збігах | Збираємо їхні C-сирці через `cc`, а не крейт (див. §5) |
| 5 | Етап 1: «вивід байт у байт як у `erl`» | Щоб друкувати, потрібні процеси (group leader, io-сервер), а вони в етапі 2 | Етап 1 перевіряємо через `io_lib:format` (чиста функція) + порівняння `term_to_binary` результату. **ETF переноситься в етап 0**: він потрібен уже для чанку `LitT` |
| 6 | GC — етап 2 | `trees`, `lists:seq(1, 1000000)` та будь-який реальний код без GC не проходять | **Простий копіюючий GC — етап 1**, покоління і тонке налаштування — етап 2 |
| 7 | TLS між нодами | Це `inet_tls_dist` з застосунку `ssl`, написаний на Erlang | Від нас потрібні тільки сокети + `crypto` NIF. Rust-TLS не потрібен |
| 8 | Старт OTP не потребує портів | `inet_config:set_hostname` під час старту `kernel` відкриває `udp_inet` порт | Код обробляє помилку (`_ -> set_hostname({ok, []})`), тому в етапі 3 `open_port({spawn_driver, _})` просто повертає помилку. Повний `inet_drv` — етап 5 |
| 9 | C-частина = `erts/emulator` | Є ще **допоміжні бінарники**: `erlexec`, `erl_child_setup` (fork для портів), `inet_gethost` (DNS через порт), `epmd`, `escript`, `erlc`, `heart`, `run_erl`/`to_erl` | Додано в етапи 3–5 (§4) |
| 10 | Бенчмарки: `bench/run.sh` | Читають `/proc/self/status`, а ця машина — macOS (M1 Pro, 10 ядер). Базові цифри з плану зняті на Linux з 2 ядрами і OTP 25 | Переписати вимір RSS кросплатформено; базові цифри знімаємо локально на цій машині (§9) |
| 11 | Rust 1.95 | Локально `rustc 1.88` | `rust-toolchain.toml` з фіксованою stable-версією, `rustup update` |
| 12 | Локальний `erl` | Глобально стоїть Erlang 27.2 + Elixir 1.18.2-otp-27; з 29-х є лише 29.0.2 | Ставимо через asdf `erlang 29.1.1` + `elixir 1.20.4-otp-29` і фіксуємо у `.tool-versions` проєкту |
| 13 | `$HOME/dev/beam` | Не git-репозиторій | `git init`, `ref/` у `.gitignore` |

### 1.1. Еталон: одна версія для всього

| Що | Версія | Звідки |
| --- | --- | --- |
| Erlang/OTP (erts, kernel, stdlib, `.beam`) | **29.1.1** | `asdf install erlang 29.1.1` |
| Elixir | **1.20.4-otp-29** | `asdf install elixir 1.20.4-otp-29` (збірка саме під OTP 29) |
| Сирці OTP для читання і тестів | тег `OTP-29.1.1` | `git -C ref/otp worktree add ../otp-29 OTP-29.1.1` |
| Специфікації (`genop.tab`, `bif.tab`, `erl_nif.h`) | з того самого тегу | копія в `spec/otp-29.1.1/` |

`.tool-versions` у корені репозиторію:

```
erlang 29.1.1
elixir 1.20.4-otp-29
```

Правила:

- Усі порівняння (диференційні тести, benchee, HTTP-навантаження) проти **цього** `erl`. Інші версії OTP не підтримуємо, поки не перейдемо на нову явно.
- Наша VM запускає ті самі `.beam` з `~/.asdf/installs/erlang/29.1.1/lib/erlang` і `~/.asdf/installs/elixir/1.20.4-otp-29`: `ROOTDIR` вказує на встановлений OTP.
- `bin/elixir` викликає `erl` через `PATH` (змінна `ERTS_BIN` у скрипті перезаписується). Тому підміна рантайму — каталог `arinsal/bin` з `erl` → `arinsal` першим у `PATH`; `mix`, `iex`, `elixir` працюють без змін.
- Збірка asdf (kerl): `KERL_CONFIGURE_OPTIONS="--without-wx --without-javac --without-odbc --with-ssl=$(brew --prefix openssl@3)"`. `wx` не ставимо навмисно: `observer` нам не потрібен, а з ним довша збірка.

## 2. Рішення, які закриваємо зараз (ADR)

Кожен рядок стає файлом `docs/adr/NNNN-*.md` у задачі S0.3. Рішення вже прийняті; ADR фіксує аргументи, щоб до них не повертатися.

| ADR | Питання | Рішення | Чому |
| --- | --- | --- | --- |
| 0001 | Формат терма | **64-бітне слово, та сама схема тегів, що в `erl_term.h`**: 2 біти primary (header/list/boxed/immed1), immed1/immed2, 6-бітний header subtag | Логіку порівняння, хешів, ETF, GC можна переносити з C рядок у рядок, без перекладу схеми. Швидкість від схеми тегів не залежить |
| 0002 | Стиснені 32-бітні вказівники | **Ні у версії 1** | Терми процесу вказують на літерали модулів і на фрагменти купи поза купою процесу, тож 4-ГБ «клітка» на процес не працює. Типізований API термів не видає сирі вказівники назовні, тому повернутися до цього можна на етапі 7 |
| 0003 | Тег «спільний терм» | **Вільний header subtag** (в OTP 29 зайнято 14 з 16), а не primary-тег | Primary-тегів лише 4 і всі зайняті. Boxed-заголовок з вказівником на спільну область з лічильником посилань — те саме, як зараз зроблено `BIN_REF` |
| 0004 | Внутрішній формат інструкцій | Rust `enum Instr` з операндами всередині (≤ 24 байти), масив на модуль; операнди вже розв'язані (номер регістра, вказівник на літерал, індекс експорту). Є місце під прапорець «останнє використання» і тип з чанку `Type` | Простий `match`-диспетчер у стабільному Rust; формат годиться і як вхід для JIT |
| 0005 | Диспетчер | `loop { match }` у **стабільному Rust**. `become` (явні хвостові виклики) тільки в nightly, тому не використовуємо | Стабільний toolchain важливіший. Швидкість дасть JIT на етапі 7, а не трюки з диспетчером |
| 0006 | Стек і купа процесу | Як у BEAM: один блок, стек росте вниз, купа вгору. Початковий розмір ~64 слова (параметр), `+h` працює | Один об'єкт на процес, дешева перевірка переповнення, GC сканує стек і купу за один прохід |
| 0007 | Точки GC | GC запускається **тільки між інструкціями** (`allocate`, `test_heap`, виклики) з відомою кількістю живих X-регістрів. BIF і NIF ніколи не запускають GC посередині: якщо не вистачає місця, пишуть у фрагмент купи | Rust-код BIF може тримати терми в локальних змінних без «handle scope». Так само влаштована BEAM |
| 0008 | `unsafe` | Дозволено в `arinsal-term`, `arinsal-gc`, гарячому циклі інтерпретатора, `arinsal-nif`, JIT. Кожен блок з коментарем `SAFETY:`; `miri` на юніт-тестах term/gc | «Тільки term і GC» з плану нереалістичне: інтерпретатор без неперевіреного доступу до регістрів буде вдвічі повільнішим |
| 0009 | Поштова скринька і сигнали | Одна MPSC-черга без замків на процес, де разом повідомлення і сигнали (link/monitor/exit). Отримувач забирає вхідну чергу одним атомарним обміном | Порядок від одного відправника зберігається автоматично, як того вимагає семантика сигналів BEAM (`NewLinking.tla`) |
| 0010 | Таблиця процесів | pid = індекс + покоління, крейт `sharded-slab` (або свій аналог з тим самим інтерфейсом) | Пошук без замків, повторне використання слотів без ABA |
| 0011 | Звільнення спільних структур | `crossbeam-epoch` для коду, ETS, таблиць атомів і експортів | Готова, перевірена реалізація того, що в BEAM зветься `ThreadProgress` |
| 0012 | Версії коду | Таблиця експортів з двома версіями (current/old), перемикання одним атомарним записом «активної генерації», як у `CodeLoading.md` | Гаряча заміна без зупинки планувальників |
| 0014 | NIF ABI | Rust-бінарник експортує `enif_*` як `#[no_mangle] extern "C"` (Linux `-rdynamic`, macOS `-export_dynamic`); `.so` вантажимо через `libloading`; структури `ErlNifEntry`, `ErlNifBinary`, `ErlNifResourceTypeInit` повторюємо байт у байт (NIF API **2.18**, 180 функцій). `ERL_NIF_TERM` — це наше слово терма, NIF-и бачать його лише через функції | Так працюють існуючі `.so` без перекомпіляції. Перевіряємо спайком у S0.10 ще до етапу 1 |
| 0015 | Вбудовані `.beam` | Preloaded-модулі (`erts/preloaded/ebin`, 22 шт.) вшиваються в бінарник (`include_bytes!`); решта OTP береться з каталогу встановленого OTP-29.1.1 (`-root` / `ROOTDIR`) | Так само, як у BEAM; `mix`/`rebar3` знаходять `lib/` звичним способом |
| 0016 | Специфікації OTP | Копіюємо `genop.tab`, `bif.tab`, `erl_nif_api_funcs.h` в `spec/otp-29.1.1/`; `build.rs` читає звідти, а не з `ref/` | Збірка не залежить від стану `ref/otp`, оновлення версії OTP видно в одному diff |
| 0017 | Ліцензія | Apache-2.0 + `NOTICE` з авторством Ericsson | Збігається з OTP, дозволяє переносити логіку з C |

## 3. Бібліотеки

Критерії: ліцензія MIT/Apache (без LGPL у статичному бінарнику), побітова сумісність там, де вона видна користувачу, і відсутність власного рантайму (tokio тільки як опційний міст).

| Задача | Беремо | Відкинули | Примітка |
| --- | --- | --- | --- |
| Глобальний аллокатор | `mimalloc` | jemalloc | Купи процесів — свої, блоки беремо з mimalloc |
| Великі області пам'яті | `memmap2`, `rustix` (`madvise`) | — | Літерали, спільні терми |
| Bignum | `num-bigint` + швидкий шлях через `i128` | `malachite` (LGPL-3.0), `rug`/GMP (LGPL) | Числа лежать у купі як масив слів; для операцій конвертуємо. Якщо профіль покаже вузьке місце — `dashu-int` (MIT/Apache) або своя арифметика по слайсах |
| Короткий формат float | `ryu` | — | Для `float_to_list(F, [short])`, `~p` |
| `float_to_list` з `decimals`/`scientific` | Свій код, сумісний з `snprintf("%.*e")` | `format!("{:e}")` | Rust друкує експоненту інакше (`e0` проти `e+00`) |
| Розбір float | `str::parse::<f64>` + свій валідатор синтаксису Erlang | `lexical` | Коректне округлення вже є в std |
| Хеші (`phash2`, внутрішній хеш map, `erlang:hash`) | **Переносимо з C** (`utils.c`, `erl_map.c`) | будь-які крейти | Потрібна побітова сумісність (DETS, порядок `maps:to_list`) |
| zlib (`term_to_binary(compressed)`, модуль `zlib`) | `libz-sys` (статичний стоковий zlib) | `flate2` з `zlib-rs` | `zlib_nif.c` відкриває низькорівневий API (`deflateParams`, вікна); стоковий zlib дає ті самі байти, що й BEAM |
| zstd (модуль `zstd` з OTP 28) | `zstd-sys` | — | |
| Регулярні вирази (`re`) | Пропатчена PCRE2 з `ref/otp/erts/emulator/pcre` через `cc` | крейт `pcre2` | Та сама версія і повернення керування на довгих збігах |
| crypto | `crypto.so` з OTP-29.1.1 + OpenSSL 3 (brew / системний) | переписувати | Працює через наш NIF ABI |
| Планувальник | `crossbeam-deque` (Chase-Lev), `crossbeam-utils`, `parking_lot` | tokio, rayon | |
| Звільнення за епохами | `crossbeam-epoch` | `seize`, `haphazard` | Можна замінити пізніше за бенчмарком |
| Таблиці атомів і експортів | Своя арена «тільки дописування» + `papaya` (map без замків) | `dashmap` | Атоми не видаляються, індекс стабільний |
| Таблиця процесів | `sharded-slab` | — | ADR 0010 |
| Ввід-вивід | `mio` (epoll/kqueue) + `rustix` для системних викликів; **`io-uring` — етап 7** | tokio як основа | Реактор живе в планувальнику (plan.md, п. 6) |
| Сокети | `socket2` | — | Для `prim_socket` і `inet_drv`-протоколу |
| Термінал | `rustix::termios` | `crossterm` | `prim_tty` потребує низького рівня |
| Час | `quanta` (TSC / `CNTVCT`) + своє колесо таймерів | `tokio::time` | |
| Завантаження NIF | `libloading` | — | ADR 0014 |
| Сигнали ОС | `signal-hook` | — | SIGTERM → `init:stop()`, SIGINT → break-меню |
| Логування VM | `tracing` (вимкнене — нульова ціна) | `log` | |
| CLI | **Власний розбір** за логікою `erlexec.c` | `clap` | `clap` не розбирає `+S 4:4`, `-eval`, `-s`, `-extra` так, як `erl` |
| JIT | `cranelift-codegen`, `cranelift-frontend`, `cranelift-jit` | LLVM, asmjit | Етап 7 |
| Тести | `proptest`, `insta` (знімки дизасемблера), `cargo-fuzz`, `divan` (мікробенчмарки) | — | |
| Фазинг програм | `erlfuzz` (WhatsApp) | — | Етап 6 |
| Tokio-міст для розширень | `tokio` за feature-флагом `arinsal_ext/tokio` | — | Тільки для hyper/tonic/quinn |

## 4. Етапи і задачі

Позначення: **S1.4** — етап 1, задача 4. «Після» — жорстка залежність. Задачі без спільних залежностей всередині етапу виконуються паралельно. Кожна задача закінчується командою перевірки.

### Етап 0 — Фундамент (2 тижні)

Мета: репозиторій, еталон, читач `.beam` і всі рішення, які дорого міняти.

| ID | Задача | Після | Перевірка |
| --- | --- | --- | --- |
| S0.1 | `git init`, `.gitignore` (`ref/`, `target/`), `rust-toolchain.toml`, workspace з порожніми крейтами, локальна перевірка `tools/check.sh` (`fmt`, `clippy`, `test`, difftest) замість CI, `LICENSE` (Apache-2.0) + `NOTICE` | — | `tools/check.sh` зелений |
| S0.2 | Еталон (§1.1): `asdf install erlang 29.1.1`, `asdf install elixir 1.20.4-otp-29`, `.tool-versions`; worktree сирців `OTP-29.1.1` | — | `erl -noshell -eval 'io:format("~s~n",[erlang:system_info(otp_version)]),halt().'` → `29.1.1`; `elixir --version` → `1.20.4` |
| S0.3 | ADR 0001–0017 з §2 | — | Файли в `docs/adr/` |
| S0.4 | `arinsal-spec`: `spec/otp-29.1.1/*.tab`, `build.rs` генерує `enum Opcode` (191, з арністю) і таблицю BIF (модуль, ім'я, арність, вид) | S0.1 | Юніт-тест: 191 опкод, 553 BIF, звірка з `beam_opcodes:opname/1` |
| S0.5 | `arinsal-etf`: `OwnedTerm` (звичайний Rust-enum, не купа) + декодер і енкодер External Term Format за `erl_ext_dist.txt`, включно зі стисненням, `deterministic`, `minor_version`, `LOCAL_EXT` | S0.1 | proptest: `erl` кодує → ми декодуємо → ми кодуємо → байти ті самі |
| S0.6 | `arinsal-beam`: IFF-контейнер, усі чанки OTP 29 (`AtU8`, `Code`, `StrT`, `ImpT`, `ExpT`, `LocT`, `FunT`, `LitT`, `Line`, `Type`, `Meta`, `Attr`, `CInf`, решта як сирі байти), компактне кодування операндів (включно з розширеними: list, fr, alloc list, literal, typed register) | S0.4, S0.5 | Читає всі `.beam` з еталонного OTP і Elixir без помилок |
| S0.7 | Дизасемблер + звірка: `tools/disasm_dump.escript` зберігає вивід `beam_disasm:file/1` для кожного модуля через `term_to_binary`, `arinsal disasm --etf` будує ту саму структуру, порівняння структурне | S0.6 | `tools/check_disasm.sh` → 0 розбіжностей на всіх модулях OTP-29.1.1 + Elixir 1.20 |
| S0.8 | Перепис BIF (`tools/bif_census`): (а) статично — імпорти всіх модулів × `bif.tab` → які BIF потрібні яким застосункам; (б) динамічно — на еталонному `erl` трасуємо виклики BIF і NIF під час `erl -noshell -eval halt()`, старту `iex` і `mix test` на порожньому проєкті | S0.6, S0.2 | `docs/bif-census.md`: список BIF з пріоритетом «етап 1 / старт OTP / Elixir / решта» |
| S0.9 | Бенчмарки: RSS без `/proc` (macOS — `getrusage`/`ps`), JSON-вивід, нові тести `ring`, `pingpong`, `map_update`, `binary_parse`, `ets`, `fanin`, `fanout`; базові цифри на цій машині (M1 Pro) | S0.2 | `bench/run.sh --json` пише `bench/baseline/*.json` |
| S0.11 | Стенд порівняння (§5): демо-ліба `examples/arinsal_demo` (`mix new --sup`), її тести, benchee-сценарії, Go/Rust-двійники, скрипти `hyperfine`/`oha`/`k6`; усе запускається на `erl` і дає базові цифри | S0.2 | `bench/compare.sh --runtime erts` пише JSON для всіх рівнів |
| S0.10 | **Спайк NIF ABI**: маленький Rust-бінарник експортує 3–4 `enif_*`, вантажить `bench/nif/nb.so`, зібраний проти справжнього `erl_nif.h`, і викликає `add` | S0.1 | Працює на macOS arm64 і Linux x86_64. Якщо ні — знаємо про це до етапу 4 |

**Готово, коли:** S0.7 дає 0 розбіжностей, а S0.10 проходить на обох платформах.

### Етап 1 — Чистий код (6 тижнів)

Мета: однопроцесний інтерпретатор, що виконує справжні `lists`, `maps`, `binary`, `string`, `io_lib`, `unicode` з OTP.

| ID | Задача | Після | Перевірка |
| --- | --- | --- | --- |
| S1.1 | `arinsal-term`: слово терма (ADR 0001), конструктори, типізовані view (`TupleRef`, `ListRef`, `MapRef`, `BinRef`), порядок і порівняння термів (`erl_utils`/`cmp`), точна рівність, хеші (`phash2`, внутрішній), атоми | S0.3 | proptest проти `erl`: `lists:sort`, `==`, `=:=`, `phash2` на випадкових термах |
| S1.2 | Купа процесу і **простий копіюючий GC** (один простір, без поколінь), фрагменти купи, off-heap бінарні дані через `Arc`, облік літералів (їх не копіюємо) | S1.1 | `miri` + стрес-тест: 10⁷ алокацій зі випадковими коренями |
| S1.3 | `arinsal-loader`: загальні опкоди → `Instr` (ADR 0004), мітки, імпорти, експорти, область літералів, таблиця fun, таблиця рядків (`Line`), прив'язка BIF, заглушки з `erlang.beam` → BIF, `on_load` (поки без виконання) | S0.6, S1.1 | Вантажить усі модулі OTP без помилок |
| S1.4 | Ядро інтерпретатора: X/Y/FR-регістри, `call`/`call_last`/`call_only`/`return`, `allocate`/`deallocate`, `test_heap` → GC, `try`/`catch`/`raise`, стектрейс з рядками, лічильник reductions (поки тільки рахує) | S1.2, S1.3 | `fib(30)` дає правильне число; виняток показує правильний стектрейс |
| S1.5a | Опкоди: арифметика, порівняння, тести типів, bignum (через `num-bigint`), float, `gc_bif*` | S1.4 | Диференційний тест арифметики на межах (±2⁵⁹, ±2⁶³, `-0.0`, NaN неможливий → `badarith`) |
| S1.5b | Опкоди: кортежі, списки, `select_val`, `select_tuple_arity`, `jump`, `get_list`/`get_hd`/`get_tl`, `put_tuple2`, `update_record` | S1.4 | — |
| S1.5c | Map: flatmap (≤ 32 ключі) і HAMT, перенесені з `erl_map.c` побітово; опкоди `put_map_*`, `get_map_elements`, `has_map_fields` | S1.4 | Порядок `maps:to_list` на 10⁵ випадкових map збігається з `erl` |
| S1.5d | Бітовий синтаксис: `bs_match`, `bs_create_bin`, `bs_get_tail`, `bs_start_match4`, `bs_test_tail2` і решта, що генерує компілятор OTP 27–29; під-бінарні дані; UTF-8/16/32 | S1.4 | Диференційні тести розбору і збирання бінарних даних |
| S1.5e | Fun і виклики: `make_fun3`, `call_fun2`, `apply`, `apply_last`, `i_call_ext`, нативні записи (опкоди 186–191) | S1.4 | — |
| S1.6a | BIF: терми (`element`, `setelement`, `*_to_list`, `list_to_*`, `make_tuple`, `atom_to_binary`…), `lists:*` (reverse, keyfind, member…), `maps:*` | S1.4, S0.8 | Прохід диференційного фазингу по кожній BIF |
| S1.6b | BIF: float → текст і назад (§3), `integer_to_list/2` з основою, `binary_to_integer`… | S1.4 | Фазинг 10⁶ випадкових float: байт у байт з `erl` |
| S1.6c | BIF: модуль `binary` (перенесення `erl_bif_binary.c`: пошук Бойєра — Мура, `split`, `matches`, `part`), `unicode:characters_to_*` (`erl_unicode.c`), `crc32`/`adler32` | S1.4 | — |
| S1.6d | ETF на купі: `term_to_binary`/`binary_to_term`/`term_to_iovec`, `external_size` поверх `arinsal-etf` | S1.4, S0.5 | Байт у байт з `erl`, включно з `compressed` і `deterministic` |
| S1.7 | Диференційний стенд `arinsal-difftest`: довгоживучий еталонний `erl` як порт-сервер (команди в ETF через stdin/stdout); `arinsal eval M F Args` для нашої VM; генератори аргументів для `lists`, `maps`, `binary`, `string`, `io_lib:format`, `unicode` | S0.5 (сервер можна писати одразу) | Звіт: % функцій і % кейсів без розбіжностей |
| S1.8 | Покриття опкодів: лічильники за feature-флагом, звіт «який опкод жодного разу не виконався» | S1.4 | — |

**Готово, коли:** `arinsal eval io_lib format '["~p~n", [#{a => [1.5, <<"x">>]}]]'` і вся диференційна батарея `lists`/`maps`/`binary`/`string`/`io_lib`/`unicode` проходять на 100%; `fib`, `nbody`, `trees` з `bench.erl` дають правильні відповіді (перші цифри інтерпретатора в `bench/`).

### Етап 2 — Процеси (6 тижнів)

Мета: багатопотокова VM з процесами, сигналами і таймерами, без старту OTP.

| ID | Задача | Після | Перевірка |
| --- | --- | --- | --- |
| S2.1 | Структура процесу (компактна: мета — < 400 байт разом з початковою купою), таблиця процесів (ADR 0010), `register`/`whereis`, словник процесу, `process_flag` | Етап 1 | 1 млн `spawn` без повідомлень; пам'ять на процес у звіті |
| S2.2 | Планувальник: N потоків, `crossbeam-deque` + глобальна черга, слот `runnext`, приспання/пробудження (≤ половини потоків шукають роботу), витіснення за reductions, пріоритети, **режим симуляції** (ADR 0013) | S2.1 | ~0% CPU у простої; `pingpong` < 1 мкс на першому проході |
| S2.3 | Сигнали: поштова скринька (ADR 0009), копіювання повідомлень (обчислення розміру → купа отримувача або фрагмент), `receive` (`loop_rec`, `remove_message`, `recv_marker_*`, `wait_timeout`), link, monitor, alias, exit, `trap_exit`, `spawn_opt`/`spawn_request`. Порядок — за `erl_proc_sig_queue` і `NewLinking.tla` | S2.1 | Перенесені тести з `erts/emulator/test/{process,signal,monitor}_SUITE` (як eunit-подібні модулі, поки без `common_test`) |
| S2.4 | Таймери: ієрархічне колесо на планувальник, `send_after`/`start_timer`/`cancel_timer`/`read_timer`, `receive after`, монотонний і системний час (`quanta`), `erlang:monotonic_time`, `time_offset` | S2.1 | 10⁶ таймерів; `timer:sleep` точність ≤ 1 мс |
| S2.5 | GC з поколіннями (young/old, high-water mark, `fullsweep_after`), облік off-heap бінарних даних на процес, `garbage_collect/1,2`, `hibernate`, `max_heap_size`, `process_info` (основні ключі) | S1.2, S2.1 | Тести з `erts/emulator/test/gc_SUITE`, які не залежать від точних чисел |
| S2.6 | Системні процеси ERTS: `erts_code_purger`, `erts_literal_area_collector`, `erts_dirty_process_signal_handler`, `erts_trace_cleaner` — вони на Erlang, потрібні їхні BIF | S2.3 | Стартують у `arinsal run` |
| S2.8 | **Спільна незмінна область для великих повідомлень** (ADR 0003, subtag `0x1`). Терм, більший за поріг (≈ 64 слова, налаштовується), при `send` копіюється один раз в окрему незмінну область з лічильником посилань; отримувач отримує вказівник. Терми в області ніколи не вказують у купи процесів, тож правило «старе не вказує на нове» зберігається. GC обробляє області так само, як літерали модулів: не копіює, лише позначає як живі й відпускає ті, на які більше немає посилань. `send` терма, що вже цілком лежить в області (пересилання A→B→C, розсилка N отримувачам, повторна відправка), — нуль копій. Облік пам'яті областей на процес, щоб GC запускався вчасно (як віртуальна купа для бінарних даних) | S2.3, S2.5 | `bench bigmsg`, нові `forward` (ланцюжок з 10 процесів) і `broadcast` (1 → 1000): ~200 нс на пересилання 1 МБ терма; RSS не росте з кількістю отримувачів |
| S2.7 | Бенчмарки процесів у `bench/compare.sh`: `tasks 1000000`, `ring`, `pingpong`, `fanin`, `fanout`, пам'ять на процес проти `erl` | S2.2–S2.5 | JSON у `bench/out/`, попередження при регресії > 5% |

S2.2, S2.3, S2.4, S2.5 паралельні після того, як S2.1 зафіксує інтерфейс `Process` і `Scheduler`. S2.8 починається, коли є S2.3 (скринька) і S2.5 (GC), і йде паралельно з S2.6–S2.7.

**Готово, коли:** 1 млн процесів у кільці обмінюються повідомленнями; `gen_server`/`supervisor` з `stdlib` працюють у `arinsal eval` без старту застосунків; `bench/` показує пам'ять на процес і `pingpong` поруч з `erl`.

### Етап 3 — Старт OTP (6 тижнів)

Мета: `arinsal -noshell -eval 'io:format("hi~n"), halt().'` зі справжніми `kernel`/`stdlib`, потім інтерактивний shell.

| ID | Задача | Після | Перевірка |
| --- | --- | --- | --- |
| S3.1 | `arinsal-cli`: розбір прапорців як у `erlexec` (`+S`, `+P`, `+h`, `-noshell`, `-eval`, `-s`, `-run`, `-boot`, `-config`, `-extra`, `-pa`/`-pz`, `ERL_FLAGS`, `ERL_AFLAGS`, `vm.args`), `ROOTDIR`, запуск `erl_init` → `init:boot/1` | Етап 2 | `init:get_arguments()` збігається з `erl` на тих самих прапорцях |
| S3.2 | `prim_file` NIF на Rust (весь інтерфейс `prim_file.erl`) + BIF `erl_prim_loader` | Етап 2 | Тести `file_SUITE` на читання й запис |
| S3.3 | Завантаження коду: `erlang:prepare_loading`/`finish_loading`, `load_module`, `check_old_code`, `erts_internal:purge_module`, дві версії (ADR 0012), `on_load`, `code:module_md5`, `beam_lib` | S1.3, S2.6 | `code:load_file`, гаряча заміна модуля в запущеному процесі |
| S3.4a | ETS, хеш-таблиці: `set`/`bag`/`duplicate_bag`, `read_concurrency`/`write_concurrency` (шардування), `safe_fixtable`, `heir`/`give_away`, `ets:info`, ітерація | Етап 2 | Частина `ets_SUITE` |
| S3.4b | ETS, `ordered_set`: дерево з **розміром піддерева у вузлі** (`mnesia.md` §«Що може дати наша VM»), `slot` за O(log n), CA-дерево для `write_concurrency` | Етап 2 | `bench/mnesia/off.erl`: `ets:slot` на офсеті 9 999 000 — мікросекунди |
| S3.4c | Match specs: компілятор і виконавець (спільні для ETS і трасування), пошук за діапазоном ключа для `ordered_set`, `ets:fun2ms` працює (він на Erlang) | S3.4a | Фазинг `ets:select` проти `erl` |
| S3.5 | `persistent_term`, `atomics`, `counters`, `erlang:system_info` (ключі з перепису S0.8), `statistics`, `erlang:memory` | Етап 2 | — |
| S3.6 | `prim_tty` NIF (termios, неблокуючий ввід), сигнали ОС (SIGTERM → `init:stop()`, SIGINT → мінімальне break-меню), `os:getenv`/`putenv`/`getpid`/`type` | Етап 2 | Інтерактивний `erl`-shell: історія, Ctrl-C, `q().` |
| S3.7 | `re` (PCRE2 з OTP), `zlib` і `zstd` NIF, `prim_buffer` NIF | Етап 2 | `re_SUITE`, `zlib_SUITE` |
| S3.8 | Мінімальні порти: `erts_internal:open_port` повертає коректну помилку для `spawn_driver` (див. §1 п. 8), `port_info`, щоб `kernel` стартував | Етап 2 | `kernel` стартує без `inet_drv` |
| S3.9 | Інтеграція старту: прогін `erl -noshell -eval halt()`, логування нереалізованих BIF (`undef` з назвою), закриття списку | S3.1–S3.8 | Цільова команда етапу + `logger` друкує звіт про помилку як у `erl` |

S3.2, S3.4a–c, S3.5, S3.6, S3.7 повністю незалежні одна від одної — найширша точка паралелізму у всьому проєкті.

**Готово, коли:** `arinsal -noshell -eval 'io:format("hi~n"), halt().'` друкує `hi`; інтерактивний shell працює; перший замір RSS голого старту проти `erl`.

### Етап 4 — Elixir (4 тижні)

| ID | Задача | Після | Перевірка |
| --- | --- | --- | --- |
| S4.1 | `arinsal-nif`: повний NIF API 2.18 (180 функцій), ресурси, `enif_send`, `enif_schedule_nif`, env для процесу і для процесу-незалежних env, `load`/`upgrade`/`unload` | S0.10, етап 3 | `bench/nif` на нашій VM |
| S4.2 | Dirty NIF без перемикання потоку (передача черги іншому потоку, якщо NIF довший за ~20 мкс) | S4.1, S2.2 | Порожній dirty-виклик < 100 нс |
| S4.3 | `crypto` з OTP-29.1.1 через наш ABI | S4.1 | `crypto_SUITE` (основні алгоритми) |
| S4.4 | Решта BIF, які викликають `elixir`, `iex`, `mix` (перепис S0.8, частина «Elixir») | Етап 3 | — |
| S4.7 | Мінімальні порти `spawn_executable` (раніше за S5.3): їх викликають `System.cmd` у benchee (інформація про CPU) і `mix` (git-залежності) | S2.3 | `System.cmd("uname", [])` |
| S4.8 | GC-події в трасуванні (`erlang:trace(Pid, true, [garbage_collection])`) — на них benchee рахує пам'ять (`memory_time`) | S2.5 | benchee з `memory_time: 1` |
| S4.5 | Допоміжні бінарники: `arinsal` приймає виклик як `erl`; обгортки `escript` і `erlc` (для `rebar3` і `mix`) | S3.1 | `rebar3 compile` і `mix compile` проходять |
| S4.6 | `arinsal_ext` v0: API розширень на Rust (`#[arinsal_fn]`, `ListRef`, `MapRef`, `Heap`, перехоплення паніки), наші BIF поступово переходять на нього | S4.1 | Приклад `fast_math` з `plan.md` |

**Готово, коли:** `iex` стартує; `mix test` у `examples/arinsal_demo` дає той самий результат, що й на `erl`; benchee-сценарії демо-ліби запускаються на обох рантаймах, у звіті видно обидва (§5).

### Етап 5 — Мережа і ноди (6 тижнів)

| ID | Задача | Після | Перевірка |
| --- | --- | --- | --- |
| S5.1 | Реактор у планувальнику (`mio`), `prim_socket` + `prim_net` NIF | Етап 3 | `socket_SUITE` (основне) |
| S5.2 | Протокол `prim_inet` на Rust (замість `inet_drv`): `tcp_inet`, `udp_inet`, `{packet, N}`, `{packet, http}` (перенесення `packet_parser.c`), `line`, `{active, N}`, `send_timeout`, `delay_send` | S5.1 | `gen_tcp_SUITE`, `inet_SUITE`; ranch/cowboy echo |
| S5.3 | Порти до зовнішніх програм: `open_port({spawn | spawn_executable, …})` через власний `erl_child_setup` на Rust, `writev` для `iolist`, `os:cmd`, `inet_gethost` | S5.1 | `os:cmd("ls")`; DNS через native-резолвер |
| S5.4 | Розподілений режим: `epmd` на Rust (`arinsal-epmd`, поки можна брати OTP-шний), handshake з cookie, кеш атомів, `dist_util` працює (він на Erlang), TLS через `inet_tls_dist` | S5.2, S4.3 | Наша нода ↔ справжній `erl` в обидва боки; `bin/app remote` |
| S5.5 | Інтеграція: `examples/http/elixir_bandit` на Arinsal, потім Phoenix hello world; Mnesia на двох нодах; RSS, запити/с і p99 проти erts, Go і Rust (oha + k6, §5.4) | S5.1–S5.4 | Цифри в `bench/out/`, таблиця в `docs/` |

S5.3 паралельна з S5.2; S5.4 чекає на S5.2.

### Етап 6 — Сумісність (безперервно, з етапу 3)

| ID | Задача |
| --- | --- |
| S6.1 | `common_test` на нашій VM; прогін `erts/emulator/test` і `lib/*/test`; звіт «% тестів по застосунках» (`tools/compat_report.sh`) |
| S6.2 | Тести Elixir + топ-100 hex-пакетів |
| S6.3 | `erlfuzz` — випадкові програми на обох VM |
| S6.4 | Покриття опкодів і BIF як умова злиття |
| S6.5 | Трасування: `erlang:trace`, `trace_pattern`, `seq_trace`, `erl_tracer` → `dbg`, `recon`, `observer` |
| S6.6 | `docs/differences.md` — навмисні відмінності; позначки в тестах |
| S6.7 | Сумісний ABI старих драйверів (`erl_driver.h`), `erl_crash.dump`, `heart`, `run_erl` |

### Етап 7 — Після паритету (оновлено 26.10.2026)

Спершу 7.A: Rust-консолідація без зміни поведінки й без втрати швидкості. Потім 7.B: прискорення понад erts, кожна техніка погоджується окремо. Деталі й порядок у розділі «Після паритету» в `plan.md`.

## 5. Стенд порівняння: наша VM проти erts, Go і Rust

Порівнюємо на чотирьох рівнях. На кожному рівні той самий код або сценарій запускається на **erts 29.1.1** і на **Arinsal**, а де має сенс — ще й на Go і Rust. Рівні 1–3 працюють з першого дня на erts: так ми з самого початку маємо базові цифри.

| Рівень | Питання | Інструмент | Коли запрацює на Arinsal |
| --- | --- | --- | --- |
| 1. Коректність | Той самий результат? | `mix test` демо-ліби + `arinsal-difftest` | Difftest — етап 1; `mix test` — етап 4 |
| 2. Мікро всередині VM | Яка операція швидша і на скільки? | **benchee** (той самий `.exs` на обох рантаймах) | Етап 4 |
| 3. Програми між мовами | Чи швидші ми за Go і наскільки близькі до Rust? | **hyperfine** + вимір пікової RSS; `bench/` (Erlang, Elixir, Go, Rust) | `bench.erl` — етап 1 (без `io`) і етап 3 (повністю) |
| 4. HTTP-сервіс | Запити/с, p99, RSS під навантаженням | **oha** (основний) + **k6** (сценарії) | Етап 5 |

### 5.1. Демо-ліба `examples/arinsal_demo`

Звичайний проєкт `mix new arinsal_demo --sup` — «типовий Elixir-код», на якому перевіряємо і сумісність, і швидкість.

| Модуль | Що навантажує в VM |
| --- | --- |
| `Demo.Pure` | `Enum`/`Stream`, рекурсія, `fib`, `nbody` на кортежах і float, дерева (`trees`) |
| `Demo.Maps` | Малі (≤ 32) і великі map, `Map.update`, структури, протоколи |
| `Demo.Text` | `String` з Unicode, `Regex` (`re`), `IO.iodata_to_binary`, `inspect` |
| `Demo.Binary` | Розбір бінарного протоколу через `<<len::32, body::binary-size(len), rest::binary>>`, CSV-парсер |
| `Demo.Cache` | GenServer + ETS (`read_concurrency`), `:persistent_term` |
| `Demo.Work` | `Task.async_stream`, `Registry`, ping-pong через `GenServer.call`, fan-out/fan-in |
| `Demo.Json` | `Jason.encode!/decode!` (залежність на чистому Elixir) |

- `test/` — ExUnit-тести на кожен модуль. Критерій: `mix test` дає ідентичний вивід (крім часу) на erts і Arinsal.
- Залежності (`benchee`, `jason`) завантажуються **на erts** (`mix deps.get` потребує hex, ssl і мережу); далі Arinsal виконує вже скомпільовані `.beam` з `_build`. Мережа для цього не потрібна до етапу 5.

### 5.2. benchee: erts проти Arinsal

Той самий скрипт `bench/<name>.exs` запускається двічі. benchee зберігає результат першого запуску і підвантажує його в другий, тому звіт показує обидва рантайми поруч, з відношенням швидкостей і довірчими інтервалами:

```elixir
# bench/maps.exs
Benchee.run(
  %{"map_update 1k" => fn -> Demo.Maps.update_loop(1_000) end,
    "big map build" => fn -> Demo.Maps.build(100_000) end},
  time: 5, warmup: 2, memory_time: 1, reduction_time: 1,
  save: [path: "bench/out/maps-#{System.get_env("RUNTIME")}.benchee",
         tag: System.get_env("RUNTIME")],
  load: System.get_env("COMPARE_WITH"),
  formatters: [Benchee.Formatters.Console,
               {Benchee.Formatters.JSON, file: "bench/out/maps-#{System.get_env("RUNTIME")}.json"}]
)
```

```bash
bench/compare.sh --suite maps
```

`compare.sh` запускає `RUNTIME=erts mix run bench/maps.exs`, потім `RUNTIME=arinsal COMPARE_WITH=bench/out/maps-erts.benchee` з каталогом Arinsal першим у `PATH`.

Що потрібно від VM, щоб benchee працював (враховано в етапі 4): `System.cmd` для інформації про систему (порти `spawn_executable`, S4.7), GC-події в `erlang:trace` для `memory_time` (S4.8), `process_info(reductions)` для `reduction_time`. Поки S4.8 не готова, запускаємо з `memory_time: 0`.

`benchee_json` (форматер JSON) дає машинний вивід: `compare.sh` порівнює з останнім збереженим результатом і показує регресії > 5%.

### 5.3. Програми між мовами: hyperfine

Для кожного тесту з `bench/` є однаковий алгоритм на Erlang, Elixir, Go і Rust; наша VM запускає той самий `.beam`, що й `erl`.

```bash
hyperfine --warmup 2 --runs 10 --export-json bench/out/fib.json \
  'erl -noshell -run bench main fib 35' \
  'PATH=arinsal/bin:$PATH erl -noshell -run bench main fib 35' \
  './gob fib 35' 'rust/target/release/bench fib 35'
```

- hyperfine міряє повний час разом зі стартом VM; програма окремо друкує час самого алгоритму. Звітуємо обидва числа: старт VM — це окрема ціль (`idle`).
- Пікова RSS — через GNU time (`gtime -f %M`) на macOS і Linux; `/proc` більше не читаємо (§1 п. 10).
- Однакові умови: `+S 4` / `GOMAXPROCS=4` / `worker_threads = 4` для тестів з паралельністю.

### 5.4. HTTP: вибір інструменту навантаження

Однаковий сервіс з трьома ендпоінтами (`/plaintext`, `/json`, `/work` — JSON і невелика обробка) у чотирьох варіантах: Go (`net/http`), Rust (`axum`), Elixir (`Bandit` + `Plug`) на erts, те саме на Arinsal. Phoenix — окремий рівень, після Bandit.

| Інструмент | Сильні сторони | Слабкі сторони | Рішення |
| --- | --- | --- | --- |
| **k6** (вже стоїть, v2.1.0) | Сценарії на JS, відкрита модель (`constant-arrival-rate`), пороги (`thresholds`) — готова перевірка «пройшло / не пройшло», WebSocket (Phoenix channels), зручний JSON-підсумок | Клієнт важкий: JS-рушій на кожен запит їсть CPU, на одній машині з сервером заважає йому і впирається в стелю раніше за сервер | **Сценарії**: логін → кілька запитів, WebSocket, перевірки коректності відповідей, пороги |
| **oha** (Rust, `brew install oha`) | Дуже легкий клієнт, фіксована частота (`-q`), поправка на coordinated omission (`--latency-correction`), JSON-вивід, HTTP/2 | Без сценаріїв, одна адреса за запуск | **Основний вимірювач** пропускної здатності і хвоста затримок |
| wrk2 | Еталон методики (фіксована частота, HdrHistogram) | Не підтримується, незручно ставити на macOS arm64 | Не беремо; oha дає те саме |
| vegeta | Фіксована частота, Go-бібліотека | Трохи важчий за oha, без переваг для нас | Запасний варіант |
| wrk, hey, ab, bombardier | Прості | Закрита модель: при сповільненні сервера зменшують навантаження і ховають хвости затримок | Не беремо |

Методика:

1. **Відкрита модель, а не «скільки влізе».** Серія частот (наприклад, 10k → 20k → … запитів/с), 30 с на крок після 10 с прогріву, фіксуємо p50/p99/p99.9, помилки і RSS сервера. Результат — «максимальна частота, за якої p99 < 10 мс», а не одне число RPS.
2. **Локально на M1 Pro (8 продуктивних + 2 енергоефективних ядра).** Прив'язати процес до ядер macOS не дає, тому ділимо ресурси кількістю потоків: сервер — 4 потоки, oha — 2–4 потоки (`-w`), решта машини вільна (без браузера, збірок і Spotlight-індексації під час заміру). Навантажувач завжди той самий для всіх рантаймів, тож його вплив однаковий. Linux і прив'язка ядер — коли з'явиться окрема машина.
3. **Однакові ресурси для всіх:** 4 ядра, `GOMAXPROCS=4`, tokio `worker_threads = 4`, `+S 4`.
4. **Три повтори, медіана;** сирі JSON з oha і k6 лежать у `bench/out/`, `compare.sh` порівнює з попереднім збереженим прогоном. Розкид між повторами > 5% — прогін недійсний.

```bash
oha -z 30s -q 20000 -c 256 --latency-correction --no-tui --output-format json http://127.0.0.1:4000/json
```

```bash
k6 run --summary-export bench/out/k6-json.json bench/http/scenario.js
```

Точні прапорці oha перевіряємо під час налаштування стенду (S0.11): у різних версіях вони змінювались.

## 6. Критичний шлях і паралельні треки

```mermaid
flowchart LR
  subgraph E0[Етап 0]
    s01[S0.1 repo] --> s04[S0.4 spec]
    s01 --> s05[S0.5 ETF]
    s04 --> s06[S0.6 .beam]
    s05 --> s06
    s06 --> s07[S0.7 disasm]
    s06 --> s08[S0.8 census]
    s02[S0.2 еталон OTP] --> s08
    s03[S0.3 ADR]
    s010[S0.10 спайк NIF]
  end
  subgraph E1[Етап 1]
    s11[S1.1 терми] --> s12[S1.2 купа+GC]
    s12 --> s14[S1.4 ядро інтерпр.]
    s13[S1.3 loader] --> s14
    s14 --> s15[S1.5a–e опкоди]
    s14 --> s16[S1.6a–d BIF]
  end
  s03 --> s11
  s06 --> s13
  E1 --> E2[Етап 2 процеси] --> E3[Етап 3 старт OTP] --> E4[Етап 4 Elixir] --> E5[Етап 5 мережа]
  E3 --> E6[Етап 6 сумісність]
  E3 --> E7[Етап 7 прискорення]
```

**Критичний шлях:** S0.1 → S0.4 → S0.6 → S1.3 → S1.4 → етап 2 (S2.1 → S2.3) → S3.1/S3.3 → S3.9 → S4.4 → S5.2 → S5.4. Він іде через одну людину (або одного головного агента); усе інше — навколо нього.

**Паралельні треки для саб-агентів:**

| Трек | Що | Коли можна почати | Залежить від |
| --- | --- | --- | --- |
| A. Еталон і інструменти | S0.2, S0.9, S0.11 (стенд порівняння), S1.7 (сервер `erl`), перепис BIF | День 1 | — |
| B. Формат | S0.5 ETF, потім S1.6d | День 1 | S0.1 |
| C. Чисті алгоритми | Float → текст, `phash2`/внутрішній хеш, `binary:*` (Бойєр — Мур), unicode, HAMT-порядок — спершу як чисті функції над Rust-типами, потім обгортки над термами | Після S0.3 | Тільки ADR 0001 |
| D. Опкоди | S1.5a–e — п'ять агентів | Після S1.4 | S1.4 |
| E. BIF | S1.6a–c — три агенти, розбиття за модулями `bif.tab` | Після S1.4 | S1.4 |
| F. Рантайм процесів | S2.2, S2.3, S2.4, S2.5 — чотири агенти | Після S2.1 | Інтерфейс `Process` |
| G. Підсистеми OTP | S3.2, S3.4a–c, S3.5, S3.6, S3.7 — до шести агентів | Етап 2 готовий | — |
| H. NIF | S0.10 спайк → S4.1 → S4.2/S4.3 | Спайк — тиждень 1 | — |
| I. Мережа | S5.1 → S5.2 ‖ S5.3 → S5.4 | Після етапу 3 | — |
| J. Ранній JIT (§9.1) | Cranelift для чистих числових функцій: `fib`, `nbody` | Після S1.5a | Формат `Instr`, чанк `Type` |

**Правила роботи з саб-агентами:**

- Одна задача = один агент в окремому git worktree (`isolation: worktree`), одна гілка, один PR.
- Задача має контракт: публічний інтерфейс (сигнатури Rust), ID тестів, команду перевірки. Інтерфейси спільних крейтів (`arinsal-term`, `Process`, `Scheduler`, API BIF) пише і змінює лише головний агент; саб-агенти їх тільки використовують.
- Кожна BIF або опкод приходить разом з диференційним тестом з `arinsal-difftest`. Без тесту PR не приймається.
- Порт логіки з C — з посиланням на файл і рядок в `ref/otp` на тезі `OTP-29.1.1` у коментарі.
- Агент не змінює `spec/`, ADR і `tools/check.sh` — тільки через головний агент.

## 7. Структура репозиторію

```
beam/
  Cargo.toml                 # workspace
  rust-toolchain.toml
  spec/otp-29.1.1/           # genop.tab, bif.tab, erl_nif_api_funcs.h (копії)
  crates/
    arinsal-spec/            # згенеровані Opcode, BIF-таблиця
    arinsal-etf/             # External Term Format на OwnedTerm
    arinsal-beam/            # читання .beam
    arinsal-term/            # терми, купа, атоми, порівняння, хеші
    arinsal-gc/
    arinsal-loader/          # .beam → Instr
    arinsal-vm/              # інтерпретатор, винятки
    arinsal-sched/           # процеси, сигнали, таймери, планувальник
    arinsal-bifs/
    arinsal-ets/
    arinsal-nif/             # erl_nif.h ABI
    arinsal-io/              # prim_file, prim_tty, prim_socket, inet, порти
    arinsal-re/              # PCRE2 з OTP
    arinsal-ext/             # публічний API розширень
    arinsal-cli/             # бінарник `arinsal` (заміна erl)
  tools/                     # disasm_dump.escript, bif_census, difftest-сервер
  bench/                     # вже є; + compare.sh, http/, out/ (у .gitignore)
  examples/arinsal_demo/     # демо-ліба: mix test + benchee
  examples/http/             # go/, rust/, elixir_bandit/ — однаковий HTTP-сервіс
  .tool-versions             # erlang 29.1.1, elixir 1.20.4-otp-29
  docs/                      # plan.md, roadmap.md, adr/, differences.md, bif-census.md
  ref/                       # otp, otp-29 (worktree), install/ — у .gitignore
```

## 8. Ризики

| Ризик | Ймовірність | Що робимо |
| --- | --- | --- |
| NIF `.so` на macOS не бачить символи `enif_*` з Rust-бінарника | Середня | Спайк S0.10 у перший тиждень. Запасний варіант — невелика C-прокладка `libarinsal_nif.dylib` з таблицею функцій |
| Порядок ключів великих map або `phash2` відрізняється | Середня | Переносимо з C дослівно; фазинг-тест в S1.5c до злиття |
| Семантика сигналів (гонки link/exit/monitor) | Висока | Режим симуляції з етапу 2, перенесені тести `signal_SUITE`, модель `NewLinking.tla` |
| Інтерпретатор повільніший за BEAM JIT у 3–5 разів до етапу 7 | Висока, очікувано | Це нормально до етапу 7; архітектура інструкцій уже готова під Cranelift |
| Обсяг BIF і NIF більший за оцінку | Висока | Перепис S0.8 дає точний список; черга робіт — лог `undef` |
| Зміни в OTP 29.x (нові патчі) | Низька | Лише патч-версії; перегенерація з `spec/` |

## 9. Домовленості (25.09.2026)

1. **Ліцензія — Apache-2.0** (ADR 0017).
2. **Публічного репозиторію і CI поки немає.** Локальний `git`, перевірка через `tools/check.sh` перед кожним комітом. Репозиторій створюємо на віхі «обганяємо Go» (§9.1).
3. **Бенчмарки — локально** на цій машині (macOS, M1 Pro). Linux-специфічне (`io_uring`, прив'язка до ядер, cgroup) — пізніше, на окремій машині.
4. **Windows** — не раніше етапу 6.

### 9.0. Критерій успіху проєкту (25.09.2026, без торгу)

Проєкт успішний **лише якщо Arinsal швидший за Go** на кожному тесті `bench/` (час і пам'ять). «Швидше за erts» результатом не вважається. Кожна задача на продуктивність має критерій прийняття «швидше за Go»; оптимізація йде паралельно з сумісністю, а не після запуску Phoenix.

### 9.0.1. Спершу архітектура, потім код (25.09.2026)

erts — еталон **поведінки**, а не архітектури. Перед початком будь-якої підсистеми (виконання/JIT, пам'ять і GC, процеси й повідомлення, мапи, ETS, бінарники, I/O) дивимось, як це зроблено всюди — Go, Rust/Tokio, JVM (HotSpot), V8, LuaJIT, OCaml 5, GHC, Pony, Koka/Lean, .NET, BeamAsm — і вибираємо найшвидший варіант, що зберігає семантику BEAM. Рішення фіксується в `docs/arch/` з оцінкою вартості операції (нс/оп, байти) проти Go.

Різниця з Go **в рази** — це ознака неправильно вибраної архітектури: підхід переглядаємо повністю, а не шліфуємо. Код під конкретний бенчмарк (розпізнавання форми коду бенчмарку) заборонений і не зливається.

### 9.1. Віха «обганяємо Go» — умова для публічного репозиторію

Віха досягнута, коли на цій машині в `bench/compare.sh` Arinsal швидший за Go на обчислювальних тестах і не програє erts на решті:

| Тест | Умова | Що для цього потрібно |
| --- | --- | --- |
| `fib 35` | Швидше за Go | JIT з дешевою арифметикою (техніки 3, 4, 6) |
| `nbody 2000000` | Швидше за Go | + розпаковані float і зміна на місці (техніки 1, 2) |
| `trees 18` | Швидше за Go і не гірше за erts | Копіюючий GC з поколіннями (етап 2) — BEAM уже тут швидша за Go |
| `tasks 1000000` | Пам'ять менша за Go і за erts | Мала початкова купа, компактний процес (етап 2) |
| `idle` | RSS менший за erts | mimalloc, ліниві таблиці (етапи 2–3) |
| `pingpong` | < 400 нс, швидше за Go | `runnext`, скринька без замків (етап 2) |

**Чесна оцінка:** інтерпретатор сам по собі Go на `fib` і `nbody` не обжене: навіть BEAM з JIT зараз у 2,2 і 17 разів повільніша за Go. `trees`, `tasks`, `idle` і `pingpong` можна виграти вже на етапі 2, а `fib` і `nbody` — лише з JIT.

**Трек J — ранній JIT (рекомендую).** Щоб дійти до віхи раніше, ніж через ~7 місяців, беремо JIT з етапу 7 у вузькому варіанті одразу після етапу 1. Cranelift компілює тільки функції з чистою арифметикою, кортежами і локальною рекурсією, використовуючи типи з чанку `Type`; усе інше лишається інтерпретатору. `bench.erl` для `fib` і `nbody` запускається через `arinsal eval bench fib '[35]'` без старту OTP, тож ці тести доступні вже після етапу 1. Трек паралельний основному шляху (етапи 2–3) і не блокує його; 3–4 тижні одного агента.

## 10. Перший тиждень

Головний агент робить S0.1 → S0.4 → S0.6. Паралельно в окремих worktree:

- агент 1: S0.2 (asdf: Erlang 29.1.1 і Elixir 1.20.4-otp-29, worktree сирців);
- агент 2: S0.5 (ETF);
- агент 3: S0.3 (ADR з §2);
- агент 4: S0.10 (спайк NIF ABI);
- агент 5: S0.9 + S0.11 (кросплатформені бенчмарки, демо-ліба, benchee/hyperfine/oha/k6 і базові цифри на erts).

Кінець тижня 2: S0.7 (0 розбіжностей з `beam_disasm`) і S0.8 (перепис BIF) — вхід для етапу 1.
