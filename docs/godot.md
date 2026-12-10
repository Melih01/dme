# Godot 4 client

`sim-godot` exposes a game to Godot 4.5+ through GDExtension. Godot never makes gameplay
decisions: it writes input and draws bodies. The simulation runs at tick rate; positions between
ticks are interpolated and mispredictions are smoothed.

## Rust side

A `cdylib` crate depending on `godot` (`features = ["api-4-5"]`), `sim-godot`, `sim-core` and your
game crate:

```rust
use godot::prelude::*;
use sim_core::math::{Quat, Vec3};
use sim_core::Sim;

struct MyGameBinding;

impl sim_godot::GodotBinding for MyGameBinding {
    type Game = mygame::MyGame;

    fn make_input(move_x: f32, move_z: f32, buttons: u32) -> mygame::Input { /* axes are -1..1 */ }

    fn collect_views(sim: &Sim<mygame::MyGame>, emit: &mut dyn FnMut(u32, u32, Vec3, Quat)) {
        // emit(stable_id, kind, position, rotation) for every body to draw
    }

    // Optional: fn info(sim) -> Vec<f32>  (score, HUD data; read with game_info())
}

sim_godot::client_class!(MyGameClient, MyGameBinding);

struct Extension;
#[gdextension]
unsafe impl ExtensionLibrary for Extension {}
```

Build it with `cargo build --release -p mygame-godot`, copy the library into the Godot project's
`bin/` folder and reference it from a `.gdextension` file (the game template ships one).
Android: `cargo ndk -t arm64-v8a build --release -p mygame-godot`. iOS: build for
`aarch64-apple-ios` and wrap the library in an `.xcframework`.

## GDScript side

```gdscript
@onready var client: MyGameClient = $MyGameClient

func _ready() -> void:
    var cert := FileAccess.get_file_as_bytes("res://server.cert.der")
    # Guest identity: "guest" + a 32-byte secret kept on the device. kind: 0 touch, 1 gamepad, 2 keyboard.
    client.connect_lobby("play.example.com:7777", cert, "guest".to_utf8_buffer() + device_secret(), 2)
    # Offline instead: client.start_offline(2, 1)

func device_secret() -> PackedByteArray:
    var path := "user://guest.key"
    if FileAccess.file_exists(path):
        return FileAccess.get_file_as_bytes(path)
    var secret := Crypto.new().generate_random_bytes(32)
    FileAccess.open(path, FileAccess.WRITE).store_buffer(secret)
    return secret

func _physics_process(_delta: float) -> void:
    var dir := Input.get_vector("left", "right", "up", "down")
    client.set_input(dir.x, dir.y, 1 if Input.is_action_pressed("jump") else 0)

func _process(_delta: float) -> void:
    var v := client.views()          # 9 floats per body: id, kind, pos.xyz, rot.xyzw
    for i in range(0, v.size(), 9):
        pass                         # move or spawn the node for id v[i]
```

First-person games also send view angles: implement `GodotBinding::make_aimed_input(move_x,
move_z, buttons, yaw, pitch)` and call `client.set_aim(yaw, pitch)` (radians) next to `set_input`.

Games driven by discrete commands instead of held axes (strategy games: select, move, build)
implement `GodotBinding::make_command(prev, args)` and call `client.send_command(args)` with a
`PackedInt32Array`. Commands are queued (up to 64) and one is handed to each tick, so none is lost
between ticks. `client.query(args)` asks the simulation a read-only, game-defined question
(`GodotBinding::query`), and `client.dev_command(args)` changes the offline simulation directly
(`GodotBinding::dev_command`; ignored in networked matches).

Other methods: `connect_quic(address, cert)`, `connect_to_server(address)` (plain UDP, dev),
`set_ticket(bytes)`, `stop()`, `state()`, `reject_reason()`, `local_slot()`, `net_stats()`,
`game_info()`, social features (`social_connect`, `social_sign_up` (new account with a name),
`social_json`, `social_command`,
`friend_code_valid`) and QR helpers (`qr_matrix`, `qr_decode`, `native_qr_*`).
See the `client_class!` and `ClientCore` docs in `crates/sim-godot/src/lib.rs` for details.

## Web export

A Godot web export can load the extension as a wasm side module (target
`wasm32-unknown-emscripten`, nightly Rust with `-Zbuild-std=std,panic_abort`, Emscripten 3.1.74,
the `godot` crate's `experimental-wasm` and `experimental-wasm-nothreads` features, and the
"Extensions Support" export option without thread support). The browser has no UDP sockets, so on
this target `sim-quic` is a stand-in that never connects: offline simulations (`start_offline`)
work, `connect_quic`, `connect_lobby` and `social_connect` return `false`. The `godot` crate
0.5.6 fails a size check on 32-bit targets; pin 0.5.5 for web builds
(`cargo update -p godot --precise 0.5.5`).
