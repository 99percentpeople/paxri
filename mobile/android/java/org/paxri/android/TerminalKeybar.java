package org.paxri.android;

import android.content.res.ColorStateList;
import android.view.HapticFeedbackConstants;
import android.widget.HorizontalScrollView;
import android.widget.FrameLayout;
import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;
import java.util.ArrayList;
import java.util.HashMap;
import android.graphics.drawable.GradientDrawable;
import android.os.SystemClock;
import android.view.Gravity;
import android.view.MotionEvent;
import android.view.ViewConfiguration;
import android.view.accessibility.AccessibilityNodeInfo;
import android.widget.Button;
import android.widget.LinearLayout;

final class TerminalKeybar extends LinearLayout {
    private static native float controlRadius();
    static final int CTRL = 1, ALT = 2, SHIFT = 4;
    private final PaxriActivity activity;
    private long session;
    private final String layout;
    private final android.content.res.Configuration configuration;
    private Colors colors;
    private int held, latched, used;
    private final ArrayList<Button> buttons = new ArrayList<>();
    private final HashMap<Button, Integer> modifiers = new HashMap<>();
    private final int[] heldCounts = new int[3];
    private final float cornerRadius;
    private final int haptic;

    TerminalKeybar(PaxriActivity activity, long session, String config, Colors colors) {
        super(activity);
        this.activity = activity;
        this.session = session;
        layout = config;
        configuration = new android.content.res.Configuration(getResources().getConfiguration());
        cornerRadius = dp(controlRadius());
        setOrientation(VERTICAL);
        setGravity(Gravity.CENTER_VERTICAL);
        setMotionEventSplittingEnabled(true);
        try {
            JSONObject settings = new JSONObject(config);
            int rowHeight = settings.getInt("row_height");
            switch (settings.getString("haptics")) {
                case "off": haptic = -1; break;
                case "light": haptic = HapticFeedbackConstants.CLOCK_TICK; break;
                case "strong": haptic = HapticFeedbackConstants.LONG_PRESS; break;
                default: haptic = HapticFeedbackConstants.KEYBOARD_TAP;
            }
            JSONArray layout = settings.getJSONArray("rows");
            // Rows with the same column count share column widths, including wide labels.
            HashMap<Integer, int[]> widths = new HashMap<>();
            ArrayList<LinearLayout> rows = new ArrayList<>();
            for (int i = 0; i < layout.length(); i++) {
                JSONArray keys = layout.getJSONArray(i);
                int[] columns = widths.computeIfAbsent(keys.length(), count -> new int[count]);
                rows.add(row(keys, rowHeight, columns));
            }
            for (LinearLayout row : rows) {
                int[] columns = widths.get(row.getChildCount());
                for (int i = 0; i < columns.length; i++) {
                    row.getChildAt(i).getLayoutParams().width = columns[i];
                }
            }
        } catch (JSONException e) {
            throw new IllegalArgumentException("Invalid terminal key rows", e);
        }
        applyColors(colors);
    }

    private int dp(float value) { return Math.round(value * getResources().getDisplayMetrics().density); }

    private static boolean repeatsOnHold(String key) {
        switch (key) {
        case "Backspace": case "Delete": case "Space":
        case "Left": case "Right": case "Up": case "Down":
        case "PageUp": case "PageDown":
            return true;
        default:
            return false;
        }
    }

    private final class KeyButton extends Button implements Runnable {
        private final String key;
        private final int modifier;
        private int pointer = MotionEvent.INVALID_POINTER_ID;
        private boolean sent;

        KeyButton(String key, int modifier) {
            super(TerminalKeybar.this.activity);
            this.key = key;
            this.modifier = modifier;
        }

        @Override public boolean dispatchTouchEvent(MotionEvent event) {
            if (event.getActionMasked() == MotionEvent.ACTION_DOWN && haptic != -1) {
                performHapticFeedback(haptic);
            }
            return super.dispatchTouchEvent(event);
        }

        @Override public boolean onTouchEvent(MotionEvent event) {
            if (modifier != 0 || key.equals("Keys")) return super.onTouchEvent(event);
            int action = event.getActionMasked();
            if (action == MotionEvent.ACTION_DOWN) {
                pointer = event.getPointerId(0);
                setPressed(true);
                // A held modifier must apply even if it is released before this key.
                sent = held != 0;
                if (sent) performClick();
                if (repeatsOnHold(key)) postDelayed(this, ViewConfiguration.getKeyRepeatTimeout());
                return true;
            }
            if (action == MotionEvent.ACTION_CANCEL) {
                cancelPress();
                return true;
            }
            if (pointer == MotionEvent.INVALID_POINTER_ID) return true;
            int index = event.findPointerIndex(pointer);
            if (index < 0) {
                cancelPress();
                return true;
            }
            boolean inside = event.getX(index) >= 0 && event.getX(index) < getWidth()
                    && event.getY(index) >= 0 && event.getY(index) < getHeight();
            if (!inside) {
                cancelPress();
            } else if ((action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_POINTER_UP)
                    && event.getActionIndex() == index) {
                cancelPress();
                if (!sent) performClick();
            }
            return true;
        }

        @Override public void run() {
            if (pointer == MotionEvent.INVALID_POINTER_ID) return;
            sent = true;
            activity.terminalAction(session, key);
            postDelayed(this, ViewConfiguration.getKeyRepeatDelay());
        }

        private void cancelPress() {
            if (pointer == MotionEvent.INVALID_POINTER_ID) return;
            removeCallbacks(this);
            pointer = MotionEvent.INVALID_POINTER_ID;
            setPressed(false);
        }

        @Override public void onCancelPendingInputEvents() {
            super.onCancelPendingInputEvents();
            cancelPress();
        }

        @Override protected void onDetachedFromWindow() {
            cancelPress();
            super.onDetachedFromWindow();
        }

        @Override public void onInitializeAccessibilityNodeInfo(AccessibilityNodeInfo info) {
            super.onInitializeAccessibilityNodeInfo(info);
            if (modifier != 0) {
                info.setCheckable(true);
                info.setChecked(isSelected());
            }
        }
    }

    private LinearLayout row(JSONArray keys, int rowHeight, int[] columns) throws JSONException {
        LinearLayout row = new LinearLayout(activity);
        row.setMotionEventSplittingEnabled(true);
        HorizontalScrollView strip = new HorizontalScrollView(activity);
        strip.setFillViewport(true);
        strip.setHorizontalScrollBarEnabled(false);
        if (session != 0) {
            strip.setOnScrollChangeListener((view, x, y, oldX, oldY) -> activity.scheduleKeybarSnapshot());
        }
        strip.addView(row, new FrameLayout.LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.MATCH_PARENT));
        addView(strip, new LayoutParams(LayoutParams.MATCH_PARENT, dp(rowHeight)));
        for (int i = 0; i < keys.length(); i++) {
            JSONArray item = keys.getJSONArray(i);
            String key = item.getString(0), label = item.getString(1);
            int bit = label.equals("Ctrl") ? CTRL : label.equals("Alt") ? ALT : label.equals("Shift") ? SHIFT : 0;
            Button button = session == 0 ? new Button(activity) : new KeyButton(key, bit);
            button.setAllCaps(false);
            button.setText(label);
            button.setSingleLine(true);
            button.setContentDescription(key);
            button.setTextSize(14);
            button.setMinWidth(0);
            button.setMinimumWidth(0);
            button.setPadding(0, 0, 0, 0);
            button.setFocusable(false);
            button.setStateListAnimator(null);
            buttons.add(button);
            int minWidth = Math.max(dp(38), (int)Math.ceil(button.getPaint().measureText(label)) + dp(10));
            columns[i] = Math.max(columns[i], minWidth);
            LayoutParams params = new LayoutParams(minWidth, LayoutParams.MATCH_PARENT, 1);
            params.setMargins(row.getChildCount() == 0 ? 0 : dp(4), dp(2), 0, dp(2));
            row.addView(button, params);
            if (session == 0) {
                button.setClickable(false);
                button.setLongClickable(false);
                continue;
            }
            if (bit == 0) {
                button.setOnClickListener(v -> activity.terminalAction(session, key));
                continue;
            }
            modifiers.put(button, bit);
            // Accessibility clicks also provide the one-shot latch.
            button.setOnClickListener(v -> { latched ^= bit; refresh(); });
            button.setOnTouchListener((v, e) -> {
                switch (e.getActionMasked()) {
                case MotionEvent.ACTION_DOWN:
                    activity.finishTerminalComposition();
                    if (heldCounts[Integer.numberOfTrailingZeros(bit)]++ == 0) {
                        held |= bit;
                        used &= ~bit;
                    }
                    button.setPressed(true);
                    break;
                case MotionEvent.ACTION_UP:
                    // Some IMEs leave the letter composing until the chord is released.
                    activity.finishTerminalComposition();
                    if (--heldCounts[Integer.numberOfTrailingZeros(bit)] == 0) held &= ~bit;
                    button.setPressed(false);
                    if ((held & bit) == 0 && (used & bit) == 0 && e.getX() >= 0 && e.getX() < v.getWidth()
                            && e.getY() >= 0 && e.getY() < v.getHeight()
                            && SystemClock.uptimeMillis() - e.getDownTime() < ViewConfiguration.getLongPressTimeout()) {
                        v.performClick();
                    }
                    break;
                case MotionEvent.ACTION_CANCEL:
                    if (--heldCounts[Integer.numberOfTrailingZeros(bit)] == 0) held &= ~bit;
                    button.setPressed(false);
                    latched &= ~bit;
                    break;
                default: return true;
                }
                refresh();
                return true;
            });
        }
        return row;
    }

    static final class Colors {
        final int panel;
        final ColorStateList fill, ink;

        Colors(int panel, int key, int pressed, int text, int selectedText) {
            this.panel = panel;
            int[][] states = {{android.R.attr.state_selected}, {android.R.attr.state_pressed}, {}};
            fill = new ColorStateList(states, new int[]{pressed, pressed, key});
            ink = new ColorStateList(states, new int[]{selectedText, text, text});
        }
    }

    private GradientDrawable surface(ColorStateList colors) {
        GradientDrawable shape = new GradientDrawable();
        shape.setCornerRadius(cornerRadius);
        shape.setColor(colors);
        return shape;
    }

    boolean reuse(long nextSession, String config, Colors nextColors) {
        if ((session == 0) != (nextSession == 0) || !layout.equals(config)
                || !configuration.equals(getResources().getConfiguration())) return false;
        session = nextSession;
        held = latched = used = 0;
        java.util.Arrays.fill(heldCounts, 0);
        for (Button button : buttons) button.setPressed(false);
        for (int i = 0; i < getChildCount(); i++) getChildAt(i).scrollTo(0, 0);
        refresh();
        if (colors != nextColors) applyColors(nextColors);
        return true;
    }

    void applyColors(Colors colors) {
        this.colors = colors;
        setBackgroundColor(colors.panel);
        for (Button button : buttons) {
            button.setBackground(surface(colors.fill));
            button.setTextColor(colors.ink);
        }
        activity.scheduleKeybarSnapshot();
    }

    int takeModifiers() {
        int active = held | latched;
        used |= held;
        latched = 0;
        refresh();
        return active;
    }

    int heldModifiers() { return held; }

    private void refresh() {
        for (Button button : modifiers.keySet()) {
            boolean selected = ((held | latched) & modifiers.get(button)) != 0;
            if (button.isSelected() != selected) {
                button.setSelected(selected);
                activity.scheduleKeybarSnapshot();
            }
        }
    }
}
