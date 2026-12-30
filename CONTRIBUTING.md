# Как помочь Freehand Rust

Начните с [открытых задач](https://github.com/yopta-labs/freehand-rust/issues).
Для небольшой правки можно сразу открыть pull request. Если предлагаете крупное изменение,
опишите в [новой задаче](https://github.com/yopta-labs/freehand-rust/issues/new/choose),
что хотите сделать и кому это поможет.

## Локальная сборка

Установите стабильный Rust, rustfmt, Clippy и Git. На Mac с Apple Silicon нужны Xcode Command Line Tools.
На Ubuntu 24.04 установите зависимости Tauri, WebKitGTK и ALSA как в [CI](.github/workflows/ci.yml):

```sh
sudo apt-get update
sudo apt-get install build-essential pkg-config libwebkit2gtk-4.1-dev libayatana-appindicator3-dev \
  librsvg2-dev patchelf libasound2-dev libwayland-dev libxdo-dev libssl-dev
```

Выполните команды из корня своей копии репозитория. При первой сборке Cargo скачает зависимости.

```sh
cd rust
cargo build --locked --workspace
./target/debug/freehand --version
```

Чтобы тестовая сессия не меняла личную историю, запустите терминальный интерфейс с отдельным профилем.

```sh
FREEHAND_HOME="$(mktemp -d)" ./target/debug/freehand
```

Профиль отделяет настройки и историю. Команды агента по-прежнему выполняются с правами вашего пользователя.

## Где искать код

В [rust/crates](rust/crates) находятся четыре части проекта.

| Каталог | Задача |
| --- | --- |
| `freehand-core` | Диалог с моделью, инструменты и история сессий |
| `freehand-cli` | Команды и терминальный интерфейс |
| `freehand-web` | Локальный веб-сервер и обработка запросов интерфейса |
| `freehand-desktop` | Приложение Tauri, системные диалоги и диктовка |

## Перед отправкой

Один pull request проще проверить, если он решает одну задачу.
При изменении поведения добавьте тест. В тестах подменяйте ответы модели локальными примерами.
Запустите проверки из каталога `rust/`.

```sh
cargo fmt --all --check
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
```

Для проверок в Chrome нужны Python 3.11 или новее, uv и Google Chrome или Chromium.
Если браузер установлен в нестандартном месте, укажите путь к нему в `FREEHAND_CHROME`.
Вернитесь в корень репозитория и пересоберите CLI, чтобы обновить встроенные ресурсы.

```sh
cd ..
cargo build --locked --manifest-path rust/Cargo.toml --bin freehand
uv run --no-project --with-requirements tests/requirements.txt python -m pytest -q tests
```

Тесты открывают интерфейс с временным профилем и запускают локальный сервер Rust.
Для проверки другой сборки укажите абсолютный путь к CLI в `FREEHAND_BIN`.
Тест диктовки `russian_example` требует локальных весов GigaAM и контрольной аудиозаписи.
Без этих файлов он пропускается.

В описании укажите шаги проверки и результат. Если часть проверок пропустили, напишите, какие и почему.
Для визуальных изменений приложите снимок экрана или фрагмент вывода терминала.
Удалите из примеров ключи, личные данные и содержимое частных проектов.

Пожалуйста, соблюдайте [правила общения](CODE_OF_CONDUCT.md).
Проект распространяется по [лицензии MIT](LICENSE). Сохраняйте сведения об авторах заимствованного кода.
Об уязвимостях [сообщайте приватно](SECURITY.md).

## Профилирование Desktop под Linux

Для отдельного двухчасового прогона нужны Xvfb, Python с `python-xlib`, `Pillow`, `psutil` и собранный Desktop.
Стенд запускает свой виртуальный дисплей 1280×860, временный профиль с локальным адресом провайдера и
синтетический диалог из 32 ответов с Markdown и кодом. Он не отправляет сообщения модели.

```sh
cargo build --manifest-path rust/Cargo.toml --locked --release --bin freehand-desktop
python3 tests/desktop_soak.py rust/target/release/freehand-desktop > memory.csv
```

Для короткой проверки добавьте `--seconds 60`. Серия из 60 прокруток сменяется паузой в 40 секунд;
последняя пауза может выйти за заданное время. Скрипт проверяет движение содержимого и завершает прогон
с ошибкой при зависании, исчезновении WebKit или превышении 2 ГиБ PSS. Успешный CSV заканчивается `complete`.
Сравнивайте несколько значений `idle` и пики `scroll` на одном стенде. Не суммируйте RSS основного процесса
и PSS дерева: это разные способы учёта, а в дерево уже входят основной процесс и WebKit.
Если падает резидентная PSS, проверьте также `web_swap_pss_mib` и `tree_swap_pss_mib` из Linux `smaps_rollup`.
Вытеснение страниц в swap не означает, что приложение освободило память. Для сравнения при разной нагрузке
на систему смотрите и на сумму PSS и SwapPss одной и той же группы процессов в конкретный момент времени.
