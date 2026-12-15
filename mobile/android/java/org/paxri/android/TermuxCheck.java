package org.paxri.android;

import android.app.Activity;
import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;

/** One read-only RUN_COMMAND check for the current application permission state. */
public final class TermuxCheck extends BroadcastReceiver {
    private static final Handler MAIN = new Handler(Looper.getMainLooper());
    private static final int UNKNOWN = 0, GRANTED = 1, BLOCKED = 2, START_FAILED = 3;
    // All operations run on the main thread. A late callback must not update a newer check.
    private static PendingIntent pending;
    private static long current;

    static void start(Context context, long id) {
        if (pending != null) pending.cancel();
        current = id;
        Intent reply = new Intent(context, TermuxCheck.class).putExtra("check", id);
        int flags = PendingIntent.FLAG_ONE_SHOT | PendingIntent.FLAG_CANCEL_CURRENT;
        if (Build.VERSION.SDK_INT >= 31) flags |= PendingIntent.FLAG_MUTABLE;
        pending = PendingIntent.getBroadcast(context, 0, reply, flags);
        int result = Termux.check(context, pending);
        if (result != 0) {
            finish(id, result == Termux.START_FAILED ? START_FAILED : UNKNOWN);
            return;
        }
        MAIN.postDelayed(() -> finish(id, UNKNOWN), 6000);
    }

    private static void finish(long id, int status) {
        if (pending == null || id != current) return;
        pending.cancel();
        pending = null;
        PaxriActivity.termuxCheckResult(id, status);
    }

    private static int status(Bundle result) {
        if (result == null) return UNKNOWN;
        if (result.getInt("err", 0) == Activity.RESULT_OK && result.getInt("exitCode", -1) == 0) {
            return GRANTED;
        }
        String error = result.getString("errmsg");
        return error != null && error.contains("allow-external-apps") ? BLOCKED : UNKNOWN;
    }

    @Override
    public void onReceive(Context context, Intent intent) {
        if (pending == null) return;
        long id = intent.getLongExtra("check", 0);
        if (id == current) finish(id, status(intent.getBundleExtra("result")));
    }
}
