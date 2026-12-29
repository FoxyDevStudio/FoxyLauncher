# Foxy Connect Guard для выделенного Fabric 1.21.1

Используйте Java 21 и Fabric Loader 0.16.14. Установите `build/foxy-connect-guard-1.21.1.jar` в `mods` и запустите [службу relay](../README.md) на той же машине. До запуска сервера положите открытый ключ подписи relay в `config/foxy-connect-admission.der` (Ed25519, X.509 SubjectPublicKeyInfo DER, 44 байта). При ошибке загрузки ключа все входы будут отклонены. После замены ключа перезапустите сервер.

```properties
server-ip=127.0.0.1
server-port=25565
online-mode=false
enforce-secure-profile=false
max-players=2
enable-rcon=false
enable-query=false
```

Порт Fabric предназначен только для локального relay. Не публикуйте его и не разрешайте недоверенным процессам подменять сервер. Сертификаты клиентов проверяет relay. Храните приватный ключ подписи отдельно от сервера и лаунчера.

## Протокол соединения

1. `ConnectionGuard` добавляет `RelayChannel` перед декодером Minecraft на loopback. Обычный вход без допуска получает `Foxy Connect: accepted invitation required`. Нулевой префикс начинает обмен с relay. На авторизацию отводится пять секунд.
2. Сервер отправляет 16 байт случайного UUID. Relay возвращает room и invitation (по 16 байт), байт роли (0 host, 1 guest) и подпись Ed25519 (64 байта) над пятью строками ASCII с разделителем LF без завершающего переноса. Поля по порядку — `foxy-open/1`, nonce, room, invitation, роль. UUID записаны строчными буквами с дефисами. Только после проверки подписи вызывается `ServerAdapter.begin` на текущем ClientConnection.
3. Получив challenge (16 байт), relay подписывает десять полей `signLease`. Управляющий кадр содержит два нулевых байта, длину ASCII-тела (uint16 BE), тело и 64 байта подписи. Сервер вызывает `ServerAdapter.renew` и один раз возвращает байт 1 после принятия первого допуска.
4. Далее relay оборачивает каждый фрагмент данных Minecraft ненулевой длиной uint16 BE. Обратный поток идёт без обёртки. Новые управляющие кадры продлевают доступ на том же соединении. Невалидный кадр закрывает канал. При потере связи `channelInactive` удаляет привязку. Без продления срабатывает `ServerAdapter.tick`.
5. `LoginGuard` и `ConfigurationGuard` проверяют допуск и совпадение offline UUID перед входом в Play. Роль, комната, приглашение и идентичность не меняются в течение канала.

## Сборка

Компилируйте все исходники из `src` в чистый каталог с Java 21, `-proc:none` и UTF-8. В classpath нужны Minecraft 1.21.1 в пространстве имён intermediary, Fabric Loader 0.16.14, Sponge Mixin и библиотеки сервера. Упакуйте классы вместе с `fabric.mod.json` и `foxy-connect.mixins.json` в корне JAR. Для сборки на подготовленном Windows-стенде из корня рабочего дерева также доступен `python -I -B audits/foxy-adapter/run.py`. Его тест проверяет только отказ при прямом входе.
