package org.picoconnectlinux.keyboard;

import java.util.HashMap;
import java.util.HashSet;
import java.util.Map;
import java.util.Set;

/** Per desktop view, used only on the Android UI thread. */
final class DesktopKeys {
    interface Sender {
        int send(String json);
    }

    private final Sender sender;
    private final Map<Integer, Set<Integer>> devices = new HashMap<>();

    DesktopKeys(Sender sender) {
        this.sender = sender;
    }

    private static boolean isTypingKey(int scan) {
        // evdev typing, navigation, keypad, international and function keys.
        // Leave headset power, volume, media, controller and mouse buttons alone.
        return (scan >= 1 && scan <= 83) || (scan >= 86 && scan <= 111)
            || scan == 117 || scan == 119 || (scan >= 121 && scan <= 127)
            || scan == 179 || scan == 180 || (scan >= 183 && scan <= 194);
    }

    private boolean send(int scan, boolean down) {
        // PssAPi accepts InputDeviceEvent JSON. 10.6.x has UInput (4), not Android (5).
        return sender.send("{\"type\":4,\"keycode\":" + scan + ",\"down\":" + down + "}") == 0;
    }

    private boolean held(int scan) {
        for (Set<Integer> keys : devices.values()) {
            if (keys.contains(scan)) return true;
        }
        return false;
    }

    boolean key(int device, int scan, boolean down, boolean repeat) {
        if (!isTypingKey(scan)) return false;
        Set<Integer> keys = devices.get(device);
        if (!down) {
            if (keys == null || !keys.remove(scan)) return false;
            if (keys.isEmpty()) devices.remove(device);
            if (!held(scan)) send(scan, false);
        } else if (keys != null && keys.contains(scan)) {
            if (repeat) send(scan, true);
        } else {
            // A held key from another app must not start repeating on focus gain.
            if (repeat) return false;
            if (!held(scan) && !send(scan, true)) return false;
            devices.computeIfAbsent(device, id -> new HashSet<>()).add(scan);
        }
        return true;
    }

    void unplug(int device) {
        Set<Integer> keys = devices.remove(device);
        if (keys == null) return;
        for (int scan : keys) {
            if (!held(scan)) send(scan, false);
        }
    }

    void release() {
        // Individual ups, not kInputDeviceNone: don't cancel the ray or other controllers.
        for (int device : new HashSet<>(devices.keySet())) unplug(device);
    }
}
