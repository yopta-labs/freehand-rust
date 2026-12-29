# Сборка Freehand Rust

Нужны стабильный Rust, Git и Xcode Command Line Tools на macOS с Apple Silicon.
Для сборки скачайте весь репозиторий. Веб-интерфейс, подсказки, значки и сведения о моделях
встраиваются в исполняемые файлы из соседних каталогов [web](../web/) и [assets](../assets/).

```sh
git clone https://github.com/yopta-labs/freehand-rust.git
cd freehand-rust/rust
cargo build --locked --workspace
./target/debug/freehand --version
```

## Запуск

Команды ниже выполняются из `rust/`. Для отдельного профиля задайте `export FREEHAND_HOME="$(mktemp -d)"`.
По умолчанию используется `~/.freehand`, общий с исходным приложением.

| Что запустить | Команда |
| --- | --- |
| Приложение Tauri | `./target/debug/freehand-desktop` |
| Терминальный интерфейс Ratatui | `./target/debug/freehand` |
| Одиночный запрос к настроенной модели | `./target/debug/freehand -p "Опиши структуру проекта"` |
| Веб-интерфейс на локальном сервере Axum | `./target/debug/freehand web` |
| Диагностика | `./target/debug/freehand doctor` |

## Голосовой ввод

В приложении для Apple Silicon нажмите ⌘⇧D или кнопку микрофона. При первом запуске подтвердите загрузку
[модели GigaAM v4 RNN-T INT8](https://huggingface.co/pdasilem/gigaam-v4-rnnt-stream-int8-onnx) с Hugging Face
(около 251 МБ). Приложение сверяет SHA-256 и хранит веса в `models/` внутри каталога профиля.

Нажмите ⌘⇧D ещё раз, дождитесь индикатора записи и продиктуйте текст. Повторное нажатие завершает запись,
Esc её отменяет. Диктовка завершается автоматически через пять минут. Распознавание выполняется локально
на CPU. Отправка черновика модели требует отдельного действия.

После успешной диктовки приложение держит загруженные графы GigaAM в памяти до пяти минут бездействия.
При каждой записи состояние распознавания создаётся заново. При закрытии окна кэш освобождается.

## Установщики для Mac

При первой сборке `ort` загружает ONNX Runtime. Для запуска приложения в режиме release выполните
`./scripts/bundle_macos_app.sh` и `open target/release/bundle/macos/Freehand.app`.

Чтобы собрать DMG, PKG, ZIP, отдельный CLI и контрольные суммы, выполните обе команды.

```sh
./scripts/build_macos_release.sh
(cd target/release/macos-dist && shasum -a 256 -c SHA256SUMS.txt)
```

[Порядок выпуска](../docs/releasing.md) · [Проверки и устройство проекта](../CONTRIBUTING.md)
