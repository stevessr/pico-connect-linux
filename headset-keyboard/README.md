# Headset Bluetooth keyboard → Linux desktop (experimental)

The [stock 10.6.6 desktop](../docs/PROTOCOL_PROFILES.md#headset-bluetooth-keyboards-106x)
forwards its on-screen keyboard, not ordinary external keyboard events. This optional patch
is for a **separately packaged companion APK that you own and sign**. It does not install
an IME, change the stock app, add permissions, open a new network connection or listen
for keys in other apps. Only the 10.6.6 companion has been built here. A 10.6.7 PC SDK
is not a substitute for testing a 10.6.7 headset client.

## Build from the repository root

Keep the original companion APK for rollback. Use JDK 17, Android SDK platform 34 and
build-tools (tested with 37.0.0), apktool 2.11.1 and `zip`. Set `ANDROID_HOME` if the SDK
is not in `~/Android/Sdk`. Use the same signing key as the original companion.

```sh
APKTOOL_JAR=/path/to/apktool.jar ./headset-keyboard/build.sh /path/to/companion.apk /path/to/signing.keystore
cargo build --release --locked --bins
```

The script rejects the stock package, checks the desktop view and SDK signatures, runs
the JVM key-state tests and checks the signer before publishing the result. The compile-only
`PssAPi` stub is not packaged. The output is `target/headset-keyboard/pico-connect-keyboard.apk`.
The script does not install it or restart the host.

## Manual test / 手动验证

1. 使用带收键诊断的 `target/release/pico-connect-gui`，已经在运行新版时不必重启。
   用 `adb devices -l` 确认头显；如果使用独立 ADB 服务，以下命令中的 `adb` 都要换成
   `adb -P <服务端口> -s <设备序列号>`。手动更新**共存版**，不需要更改输入法或开启 PCH：

   ```sh
   adb install --no-incremental -r target/headset-keyboard/pico-connect-keyboard.apk
   ```

2. 更新前后版本名可能相同。确认安装成功后从「互联 Mod」而非「互联」连接电脑，唤醒蓝牙键盘，
   在头显里点一下电脑桌面。在空白编辑器里按 `Shift+A`，松开后按 `a`，
   再长按退格并松开。英文布局应得到 `Aa`，退格松开后应停止删除。按住 Shift 切走桌面，
   松开后回到桌面，确认没有卡键。再分别测试屏幕键盘、蓝牙断开和重连。
3. 需要定位时，查看下面两处。两端诊断只标记事件类型或提交结果，不显示输入内容：

   - `adb logcat -s PicoDesktopKeys:I`：首次提交或结果变化时显示
     `InputDeviceEvent type=4, SDK result=0` 等。0 只说明本地 SDK 接收了请求，不代表电脑收到。
   - 电脑端日志：`HMD InputDeviceEvent: kInputDeviceKeyboardUInput` 表示主机在有效桌面会话中
     收到了该类型的首次按下。若有此日志但没输入，检查 Linux 的 `/dev/uinput` 权限和目标窗口焦点。
     `kInputDeviceKeyboardWindows` 或 `kInputDeviceKeyboardApple` 是官方屏幕键盘使用的类型。
4. 回退：`adb install --no-incremental -r /path/to/companion.apk` 装回原来的同签名共存包。

The patch handles pre-IME and ordinary events only on the visible, focused desktop surface.
It accepts external alphabetic keyboards with Linux scan codes (including Bluetooth and USB),
not software, media or controller buttons. A key consumed by the headset OS before it reaches
the view cannot be forwarded. Key layout and composition are handled on Linux. Focus loss,
pause, detach and device removal release held keys. The host ignores keyboard packets outside
an active desktop and releases held keys when the last display stops.
