# Freehand Rust

[![CI](https://github.com/yopta-labs/freehand-rust/actions/workflows/ci.yml/badge.svg)](https://github.com/yopta-labs/freehand-rust/actions/workflows/ci.yml)
[![Релиз](https://img.shields.io/github/v/release/yopta-labs/freehand-rust)](https://github.com/yopta-labs/freehand-rust/releases/latest)
[![Лицензия MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

Freehand Rust - агент для работы с кодом в приложении на Mac, в браузере и в терминале.
Он читает проект, меняет файлы и запускает команды. Начатый в приложении диалог можно продолжить из CLI.

**[Скачать для Mac с Apple Silicon][dmg]** · [Все сборки и SHA-256][latest] · [Что нового](CHANGELOG.md)

![Демонстрационный диалог о сравнении версий в интерфейсе Freehand Rust](docs/assets/freehand-rust.png)

## Первый запуск

1. Скачайте [DMG][dmg] и перетащите Freehand в «Программы». При обновлении сначала закройте приложение через ⌘Q.
2. Откройте Freehand и выберите папку проекта, которому доверяете.
3. Подключите модель в настройках. По умолчанию Freehand хранит историю и настройки в `~/.freehand`.
4. Попробуйте запрос «Найди, где обрабатывается загрузка истории чата. Объясни код и покажи связанные тесты».

Сборка для macOS подписана локально (ad-hoc) и не проходила нотаризацию Apple.
Проверить файл можно по [контрольным суммам][latest].

> Агент выполняет команды с правами вашего пользователя. Содержимое запроса и контекст проекта
> могут передаваться выбранной модели. [Подробнее о безопасности](SECURITY.md).

## Обновление

Если у вас версия 0.0.4 или раньше, один раз установите [новый выпуск][latest] вручную.
Начиная с 0.0.5 откройте **Settings → About → Check for updates**.
Приложение сверит версию с последним стабильным релизом Yopta Labs. Если доступно обновление,
появится ссылка на страницу загрузки. Установка запускается вручную.

## Возможности

- **Длинные диалоги.** При прокрутке вверх Freehand подгружает историю и сохраняет позицию чтения.
- **Вложения.** В приложении текстовые файлы больше 200 КБ прикрепляются по пути (`Local file`).
  Агент может читать их частями. Не перемещайте файл, пока он нужен. В браузере текст до 16 МБ
  на файл отправляется целиком (`Contents`) и должен помещаться в контекст модели.
- **Локальная диктовка.** Нажмите ⌘⇧D, подтвердите загрузку GigaAM и продиктуйте задачу.
  Распознанный текст остаётся в черновике. Перед отправкой его можно исправить.
- **Расход токенов.** Счётчик под полем ввода показывает расход текущей сессии. В настройках доступна статистика.
- **[Серверы MCP](rust/README.md#подключение-mcp).** Настройте постоянные локальные процессы и вход через OAuth.
- **[Папки и Skills](rust/README.md#дополнительные-папки-и-общие-skills).** Добавьте соседнюю папку в поиск
  через `@` командой `/add-dir` или используйте общие навыки из `~/.agents/skills`.
- **Работа в терминале.** Откройте интерактивный TUI, отправьте одиночный запрос или запустите локальный веб-сервер.

## CLI

Распакуйте [архив CLI][cli] в отдельную папку. Из этой папки можно запустить любую из команд.

```sh
./freehand --help
./freehand
./freehand -c
./freehand web
```

Для тестового профиля используйте `FREEHAND_HOME="$(mktemp -d)" ./freehand`.

## Разработка

В [rust/](rust/) находится рабочее пространство Cargo. [Веб-интерфейс](web/) и [ресурсы](assets/)
встраиваются при сборке. Python и Node.js для запуска готового приложения не нужны.

[Сборка из исходников](rust/README.md) · [Участие в проекте](CONTRIBUTING.md) · [Помощь](SUPPORT.md)

Freehand Rust развивает [Microsoft FreeHand](https://github.com/microsoft/FreeHand) независимо в Yopta Labs.
Сохранены история изменений, [лицензия MIT](LICENSE) и [уведомления об авторстве](THIRD_PARTY_NOTICES.md).
[Код исходной реализации на Python и Electron][legacy] доступен в истории проекта.

[dmg]: https://github.com/yopta-labs/freehand-rust/releases/download/v0.0.5/Freehand-0.0.5-arm64.dmg
[cli]: https://github.com/yopta-labs/freehand-rust/releases/download/v0.0.5/freehand-cli-0.0.5-aarch64-apple-darwin.tar.gz
[latest]: https://github.com/yopta-labs/freehand-rust/releases/latest
[legacy]: https://github.com/yopta-labs/freehand-rust/tree/v0.0.4
