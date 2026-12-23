# Выпуск Freehand Rust для macOS

1. Обновите `workspace.package.version` в [Cargo.toml](../rust/Cargo.toml) и `version`
   в [tauri.conf.json](../rust/crates/freehand-desktop/tauri.conf.json). В `rust/` выполните
   `cargo update --workspace --offline` и проверьте изменения `Cargo.lock`.
2. Обновите ссылки на DMG и CLI в [README](../README.md) и добавьте запись в [историю](../CHANGELOG.md).
   Выполните [проверки](../CONTRIBUTING.md) и дождитесь успешного CI для коммита выпуска.
3. Соберите [установщики](../rust/README.md) на Apple Silicon из чистой копии этого коммита.
   В GitHub Actions сборку можно запустить вручную через CI с параметром `package`.
   Этот сценарий только сохраняет файлы для проверки.
4. Сверьте контрольные суммы, проверьте `hdiutil verify` для DMG и `codesign --verify --deep --strict`
   для приложения. Запустите приложение с отдельным профилем и сравните `freehand --version` с версией в Finder.
5. Создайте тег `vX.Y.Z` на проверенном коммите и черновик GitHub Release. Приложите DMG, PKG, ZIP, архив CLI
   и `SHA256SUMS.txt`. Укажите архитектуру, тип подписи и статус нотаризации. Сверьте файлы перед публикацией.
6. После публикации откройте [последний релиз](https://github.com/yopta-labs/freehand-rust/releases/latest),
   скачайте файлы заново и сверьте SHA-256. В **Settings → About** проверьте, что новая сборка актуальна.

Адрес репозитория задаёт `workspace.package.repository` в Cargo. Сохраняйте идентификаторы приложения
и пакета macOS при обновлении, чтобы существующие установки распознавались системой.
