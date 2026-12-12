package org.picoconnectlinux.keyboard;

import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;

public final class DesktopKeysTest {
    public static void main(String[] args) {
        List<String> sent = new ArrayList<>();
        DesktopKeys keys = new DesktopKeys(json -> { sent.add(json); return 0; });
        for (int ignored : new int[] { -1, 0, 114, 115, 116, 164, 248, 272, 65535 }) {
            assert !keys.key(9, ignored, true, false);
        }
        assert !keys.key(9, 30, true, true);
        assert !keys.key(9, 30, false, false);
        assert sent.isEmpty();

        assert keys.key(9, 54, true, false);  // Right Shift
        assert keys.key(9, 30, true, false);  // A
        assert keys.key(9, 30, true, true);
        assert keys.key(9, 30, false, false);
        keys.unplug(9);
        assert sent.equals(Arrays.asList(
            "{\"type\":4,\"keycode\":54,\"down\":true}",
            "{\"type\":4,\"keycode\":30,\"down\":true}",
            "{\"type\":4,\"keycode\":30,\"down\":true}",
            "{\"type\":4,\"keycode\":30,\"down\":false}",
            "{\"type\":4,\"keycode\":54,\"down\":false}")) : sent;

        sent.clear();
        keys.key(9, 29, true, false);
        keys.key(10, 29, true, false);
        keys.unplug(9);
        assert sent.size() == 1;
        keys.release();
        keys.release();
        assert !keys.key(10, 29, true, true);
        assert !keys.key(10, 29, false, false);
        assert sent.equals(Arrays.asList(
            "{\"type\":4,\"keycode\":29,\"down\":true}",
            "{\"type\":4,\"keycode\":29,\"down\":false}")) : sent;

        DesktopKeys offline = new DesktopKeys(json -> 32769);
        assert !offline.key(9, 30, true, false);
        assert !offline.key(9, 30, true, true);
        assert !offline.key(9, 30, false, false);
    }
}
