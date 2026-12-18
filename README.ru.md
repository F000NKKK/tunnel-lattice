# Tunnel Lattice

Нативные устройства TUN/TAP на Rust с реактором Async Lattice 0.5.0,
который передаёт вызывающее приложение.

Для обнаружения возможностей используется Cap Potentia Core 0.1.0.
Реализации `CapabilityProvider` указывают `type Set = Capability`.
Объявленная возможность не даёт разрешения и не гарантирует, что конкретное
устройство откроется: окончательный ответ даёт сама операция.

| Фича | Нативный провайдер | Возможности |
| --- | --- | --- |
| `linux` | Linux TUN/TAP | Именованные устройства, persistence, multi-queue и сегментация Linux TUN |
| `macos` | utun и feth/BPF | TUN и TAP с автоматическими именами; без Linux persistence и multi-queue |
| `windows` | Wintun | TUN с доверенной DLL Wintun. Нативного Windows TAP пока нет. |

В конкретном Windows-бэкенде `WindowsDevice::recv_packet` возвращает
перемещаемый `WindowsPacket`, удерживающий слот драйвера. Читайте его байты
на месте; освободите пакет перед переводом устройства в Down. Это контракт
нативного приёма, а не гарантия zero-copy для отправки и общих потоков.
`send_packet_parts` записывает заимствованные диапазоны непосредственно
в один TX-слот без промежуточного пакета; копия в кольцо остаётся.

Новый `AsyncPacketSource` доступен и через `Handle` для нативного Wintun.
Для устройств с заимствованным I/O создайте `MateriaPool` (Mem Materia 0.5.0) и используйте
`handle.pooled_packet_source(&pool)?.recv_packet().await`, импортировав
`AsyncPacketSource`. При исчерпании пула возвращается `Error::PoolExhausted`
до чтения устройства. `MateriaPacket` владеет исходным слотом и диапазоном
полезных байтов. Копии внутри провайдера этот адаптер не устраняет.

Фича `ethernet` открывает `Handle::recv_pooled_ethernet` для TAP. Tunnel читает в слот Materia вызывающей стороны и передаёт этот же буфер во владение `EthernetFrame` из Link Lattice. MAC и полезная нагрузка читаются из исходных байтов. TUN отклоняется до чтения; копирование из ядра в буфер не отменяется.

Новый `AsyncPacketSink` передаёт исходного владельца нативной асинхронной
операции отправки:

```rust,ignore
use tunnel_lattice::{AsyncPacketSink, AsyncPacketSource};

let packet = device.pooled_packet_source(&pool)?.recv_packet().await?;
let (packet, result) = device.send_packet(packet).await;
result?;
drop(packet); // вернуть исходный слот
```

Владелец возвращается при успешном завершении и при ошибке. При отмене
память освобождается только после завершения нативного доступа. Linux/macOS
читают непосредственно из исходного диапазона, а Wintun по-прежнему требует
копирования в отдельное TX-кольцо. Промежуточный пакет не создаётся.

Для передачи одного пакета из нескольких заимствованных диапазонов
нативные провайдеры реализуют `AsyncPacketPartsSink`, который также
переэкспортируется из `tunnel-lattice-async`:

```rust,ignore
use tunnel_lattice::{AsyncPacketPartsSink, PacketParts};

let ranges: [&[u8]; 2] = [&header, payload];
device.send_parts(PacketParts::new(&ranges)?).await?;
```

До 64 непустых диапазонов передаются как один пакет без промежуточного
объединения в пользовательской памяти. Копирование в TX-кольцо Wintun
остаётся обязательным.

Чтобы сохранить исходного владельца буфера при добавлении заимствованного
заголовка и хвоста, используйте адаптер из `tunnel-lattice-async`,
также доступный через фасад:

```rust,ignore
use tunnel_lattice::send_framed_packet;

let (packet, result) = send_framed_packet(&device, &header, packet, &[]).await;
result?;
drop(packet);
```

Владелец возвращается без изменений даже при ошибке валидации или передачи.
Адаптер передаёт один готовый пакет и не рассчитывает протокольные
заголовки или контрольные суммы.

Бэкенда по умолчанию нет. Включите фичу для нужной ОС или передайте
собственную реализацию платформенных контрактов в `Tunnel::new`.
`tun-rs`, Tokio и async-io не входят в библиотеку и используются как
соперники только в отдельном неопубликованном бенчмарке.

Для Linux и macOS передайте реактор своего приложения:

```rust,ignore
let runtime = async_lattice::native::Runtime::new()?;
let tunnel = tunnel_lattice::Tunnel::with_reactor(runtime.handle().reactor().clone());
let device = tunnel.open(tunnel_lattice::DeviceConfig::new(tunnel_lattice::DeviceKind::Tun))?;
```

На Windows передайте доверенную DLL и реактор в
`WindowsBackend::with_reactor`, затем оберните провайдер в `Tunnel::new`.
Создание провайдера не открывает интерфейс и не запускает рантайм.

Для создания и настройки устройства нужны права ОС. IP-адреса и
маршруты настраиваются отдельно через Net Lattice. На потоке рантайма
используйте асинхронные операции с пакетами, а блокирующие операции
оставляйте обычным потокам. Подробнее в [архитектуре](ARCHITECTURE.ru.md).

```sh
python3 scripts/check_architecture.py --self-test
python3 scripts/check_architecture.py
python3 scripts/check_architecture.py --resolved
cargo test --workspace --all-features
```

Микробенчмарки буферов используют моделируемые устройства.
[Отдельный forwarder](bench/forwarder/README.md) сравнивает нативный
Linux-путь с tun-rs на реальных TUN и не входит в workspace библиотеки.
