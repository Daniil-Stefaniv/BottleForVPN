# Appliance Погребка

Корневые файловые системы для WSL2-дистрибутивов, в которых живёт `bottle-agent`.
После `wsl --import` агент стартует через boot-команду `/etc/wsl.conf` и поднимает
control-сервер на `0.0.0.0:7777`. Демон и агент используют RPC **protocol v4**.

## Основной Alpine appliance

Дистрибуция WSL — `pogrebok`, артефакт — `artifacts/pogrebok-rootfs.tar.gz`.

Состав:

- **Alpine 3.22** (x86_64/musl);
- `wireguard-go`, `wireguard-tools`, `openvpn`, `openconnect`;
- **openfortivpn 1.24.2**, собранный из закреплённого upstream-тега;
- **snx-rs 6.7.0**, статический musl-бинарник с vendored OpenSSL/SQLite;
- `ppp`, `iproute2`, `iptables` (legacy backend) и CA-сертификаты;
- `/bin/bottle-agent`, `/etc/wsl.conf`, `/etc/bottle-appliance-version`.

Сборка (нужны Docker с `linux/amd64` и доступ к upstream-источникам):

```bash
bash appliance/build-rootfs.sh
```

Скрипт собирает `pogrebok-appliance:latest`, проверяет запуск агента и
`--version` всех четырёх процессных VPN-клиентов (`openvpn`, `openconnect`,
`openfortivpn`, `snx-rs`), затем атомарно экспортирует rootfs. Smoke проверяет
наличие и запуск бинарников, но не подключение к реальному VPN-шлюзу.

## Отдельный КриптоПро NGate appliance

Дистрибуция WSL — `pogrebok-ngate`, артефакт —
`artifacts/pogrebok-ngate-rootfs.tar.gz`. База — **Debian 12 (glibc)**, потому
что официальные пакеты КриптоПро нельзя заменить Alpine/musl-совместимыми.

В репозитории нет проприетарных пакетов, лицензий и сертификатов. Пользователь
должен по своей лицензии получить официальные **КриптоПро CSP** и
**cprongate-console** для `linux/amd64`, распаковать их `.deb` в отдельный
каталог и передать его скрипту:

```bash
bash appliance/build-ngate-rootfs.sh /путь/к/распакованным-deb
```

Скрипт намеренно завершается с инструкцией, если каталог не указан или в нём
нет одновременно пакетов CSP и консольного NGate. На время Docker build пакеты
копируются в `appliance/.ngate-packages/` (каталог исключён из Git) и сразу
после сборки удаляются оттуда. Права на распространение готового rootfs
определяются лицензиями КриптоПро.

Smoke проверяет агент, сетевые утилиты, наличие
`/opt/cprongate/ngateconsoleclient` и отсутствие неразрешённых динамических
библиотек по `ldd`. Для каждой NGate-бутылки агент запускает `ngatetun` в её
network namespace и останавливает вместе с ней: локальный командный сокет
службы недоступен консольному клиенту из другого namespace. Автоматический
ввод пароля через stdin, создание интерфейса и прохождение MFA необходимо
дополнительно проверить на конкретной версии официального клиента и реальном
шлюзе; сертификатный неинтерактивный вход
предпочтителен.

## Установка и обновление rootfs

Демон ищет основной rootfs в `<data>/appliance/`, затем рядом с exe в
`appliance/`. NGate rootfs должен называться `pogrebok-ngate-rootfs.tar.gz` и
лежать рядом с основным. Без него остальные протоколы работают, а запуск
NGate выдаёт понятную ошибку со ссылкой на скрипт сборки.

После смены RPC до v4 основной appliance обновляется один раз:

```powershell
pogrebok.exe upgrade
```

Профили и зашифрованная БД не удаляются. При обычных последующих стартах
существующая дистрибуция переиспользуется, повторный импорт не выполняется.

Для ручной проверки основного образа:

```powershell
wsl --import pogrebok <каталог-для-distro> artifacts\pogrebok-rootfs.tar.gz
wsl -d pogrebok -- cat /etc/bottle-appliance-version
wsl --unregister pogrebok
```

Токен control-протокола лежит в дистрибутиве в `/etc/bottle-agent/token`;
выводить его в журнал или передавать третьим лицам нельзя.

## Portable-сборка

```powershell
powershell -File scripts/build-portable.ps1 `
  -RootfsPath artifacts\pogrebok-rootfs.tar.gz `
  -GuiExePath gui\src-tauri\target\release\pogrebok-gui.exe `
  -NoArchive
```

Если рядом с основным rootfs есть `pogrebok-ngate-rootfs.tar.gz`, portable
копирует и его. Можно задать путь явно параметром `-NGateRootfsPath`.
NGate rootfs обязателен: при его отсутствии сборка завершается ошибкой до
очистки прежнего portable-каталога. Локальная разработка использует
`-NoArchive`: результат — только `dist/portable/Pogrebok/`, без ZIP.

## MSI и релизный CI

MSI принимает тот же обязательный параметр `-NGateRootfsPath` и устанавливает
оба образа в `Program Files\Pogrebok\appliance\`:

```powershell
powershell -File installer/msi/build-msi.ps1 `
  -RootfsPath artifacts\pogrebok-rootfs.tar.gz `
  -NGateRootfsPath artifacts\pogrebok-ngate-rootfs.tar.gz `
  -GuiExePath gui\src-tauri\target\release\pogrebok-gui.exe
```

Проприетарные исходные `.deb` в Git не добавляются. Для релизного CI готовый
NGate rootfs размещают на доступном раннеру HTTPS-сервере и фиксируют двумя
переменными репозитория: `NGATE_ROOTFS_URL` и `NGATE_ROOTFS_SHA256`. При
ручном запуске их можно передать одноимёнными входами в нижнем регистре.
CI скачивает образ, сверяет SHA-256 и передаёт его в оба установщика. Без этих
параметров или при несовпадении хэша релиз останавливается, а не публикует
комплект без NGate. Версия внутри каждого rootfs и наличие исполняемых файлов
NGate также проверяются до сборки пакетов. Права на размещение и распространение
готового rootfs определяются лицензиями КриптоПро.

Windows/WSL integration входит в зависимости релиза и не является
информационным `continue-on-error`: сбой подключения демона к агенту блокирует
публикацию. Install-smoke отдельно проверяет оба rootfs внутри MSI и portable.
