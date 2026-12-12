package org.picoconnectlinux.keyboard;

import android.content.Context;
import android.graphics.Rect;
import android.hardware.input.InputManager;
import android.opengl.GLSurfaceView;
import android.util.AttributeSet;
import android.util.Log;
import android.view.InputDevice;
import android.view.KeyEvent;
import com.picoxr.streaming.picoconnecthmd.PssAPi;

/** Base class for the 10.6.x desktop surface only. No service or global input listener. */
public class KeyboardSurface extends GLSurfaceView implements InputManager.InputDeviceListener {
    private int lastResult = Integer.MIN_VALUE;
    private final DesktopKeys keys = new DesktopKeys(this::submit);

    public KeyboardSurface(Context context, AttributeSet attrs) { super(context, attrs); }
    public KeyboardSurface(Context context) { super(context); }

    private int submit(String json) {
        int result = PssAPi.sendInputDeviceEvent(json);
        if (result != lastResult) {
            Log.i("PicoDesktopKeys", "InputDeviceEvent type=4, SDK result=" + result);
            lastResult = result;
        }
        return result;
    }

    private boolean forward(KeyEvent event) {
        int action = event.getAction();
        if ((action != KeyEvent.ACTION_DOWN && action != KeyEvent.ACTION_UP)
                || !isFocused() || !hasWindowFocus() || !isShown()
                || !event.isFromSource(InputDevice.SOURCE_KEYBOARD)) return false;
        InputDevice device = event.getDevice();
        return device != null && device.isExternal() && !device.isVirtual()
                && device.getKeyboardType() == InputDevice.KEYBOARD_TYPE_ALPHABETIC
                && keys.key(device.getId(), event.getScanCode(),
                        action == KeyEvent.ACTION_DOWN, event.getRepeatCount() != 0);
    }

    @Override public boolean onKeyPreIme(int code, KeyEvent event) {
        return forward(event) || super.onKeyPreIme(code, event);
    }

    // Events consumed before the IME won't reach this fallback.
    @Override public boolean dispatchKeyEvent(KeyEvent event) {
        return forward(event) || super.dispatchKeyEvent(event);
    }

    @Override protected void onFocusChanged(boolean focused, int direction, Rect previous) {
        if (!focused) keys.release();
        super.onFocusChanged(focused, direction, previous);
    }

    @Override public void onWindowFocusChanged(boolean focused) {
        if (!focused) keys.release();
        super.onWindowFocusChanged(focused);
    }

    @Override public void onPause() {
        keys.release();
        super.onPause();
    }

    @Override protected void onAttachedToWindow() {
        super.onAttachedToWindow();
        getContext().getSystemService(InputManager.class).registerInputDeviceListener(this, null);
    }

    @Override protected void onDetachedFromWindow() {
        getContext().getSystemService(InputManager.class).unregisterInputDeviceListener(this);
        keys.release();
        super.onDetachedFromWindow();
    }

    @Override public void onInputDeviceRemoved(int id) { keys.unplug(id); }
    @Override public void onInputDeviceAdded(int id) {}
    @Override public void onInputDeviceChanged(int id) {}
}
