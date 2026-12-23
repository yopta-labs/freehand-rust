# История выпусков Freehand Rust

## [0.0.5](https://github.com/yopta-labs/freehand-rust/releases/tag/v0.0.5)

- В **Settings → About** появилась проверка стабильных релизов Yopta Labs.
  Приложение сравнивает версии и предлагает открыть страницу загрузки, если вышла новая.
  При сбое сети доступна ссылка для ручной проверки.
- При сборке пакета macOS версии Cargo и Tauri сверяются перед упаковкой.
  Установщик больше не очищает все расширенные атрибуты приложения.
- В основной ветке осталась реализация на Rust и Tauri. Браузерные тесты запускаются с сервером Rust.
  GitHub Actions проверяет форматирование, тесты, Clippy и интерфейс в Chrome.

## [0.0.4](https://github.com/yopta-labs/freehand-rust/releases/tag/v0.0.4)

- При прокрутке вверх видимые сообщения остаются на месте, пока загружается предыдущая часть истории.
- Добавлены локальная диктовка GigaAM, счётчик токенов сессии и отображение лимитов ChatGPT.
- Исправлена линковка ONNX Runtime при сборке для Apple Silicon.

[Более ранние выпуски Freehand Rust](https://github.com/Sinka-ai/FreeHand/releases) ·
[История исходного проекта](https://github.com/microsoft/FreeHand/blob/main/CHANGELOG.md)
