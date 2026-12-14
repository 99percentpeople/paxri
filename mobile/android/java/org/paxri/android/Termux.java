package org.paxri.android;

import android.app.PendingIntent;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageInfo;
import android.content.pm.PackageManager;
import android.content.pm.ServiceInfo;

/** Only user actions request access. Background and peer requests can never open a prompt. */
final class Termux {
    private static final String RUN = "com.termux.RUN_COMMAND";
    private static final String PERMISSION = "com.termux.permission.RUN_COMMAND";
    private static final String PACKAGE = "com.termux";
    private static final String SERVICE = "com.termux.app.RunCommandService";
    // Keep these values in sync with TermuxState in the Android host.
    private static final int MISSING = 0;
    private static final int UNSUPPORTED = 1;
    private static final int NEEDS_PERMISSION = 2;
    private static final int GRANTED = 3;

    private static int detect(Context context) {
        try {
            PackageInfo app = context.getPackageManager().getPackageInfo(PACKAGE, PackageManager.GET_SERVICES);
            if (app.services != null) {
                for (ServiceInfo service : app.services) {
                    if (SERVICE.equals(service.name) && service.exported && service.enabled
                            && PERMISSION.equals(service.permission)) {
                        return context.checkSelfPermission(PERMISSION) == PackageManager.PERMISSION_GRANTED
                            ? GRANTED : NEEDS_PERMISSION;
                    }
                }
            }
            return UNSUPPORTED;
        } catch (PackageManager.NameNotFoundException e) {
            return MISSING;
        } catch (SecurityException e) {
            return UNSUPPORTED;
        }
    }

    static int refresh(Context context) {
        int state = detect(context);
        PaxriActivity.termuxStateChanged(state);
        return state;
    }

    static void open(PaxriActivity activity) {
        try {
            Intent intent = activity.getPackageManager().getLaunchIntentForPackage(PACKAGE);
            if (intent != null) {
                activity.startActivity(intent);
                return;
            }
        } catch (android.content.ActivityNotFoundException | SecurityException ignored) {
            // The app can be disabled or removed while the guide is open.
        }
        refresh(activity);
        activity.showToast("Unable to open Termux.");
    }

    static final int ALLOW = 72;
    static final int SELECT = 73;

    static void request(PaxriActivity activity, boolean select) {
        int state = refresh(activity);
        if (state < NEEDS_PERMISSION) {
            activity.showToast("Open a Termux build with RUN_COMMAND support first.");
        } else if (state == NEEDS_PERMISSION) {
            activity.requestPermissions(new String[]{PERMISSION}, select ? SELECT : ALLOW);
        } else {
            PaxriActivity.termuxAccessResult(select, true);
        }
    }

    static int check(Context context, PendingIntent reply) {
        Intent intent = new Intent(RUN).setClassName(PACKAGE, SERVICE)
            .putExtra(RUN + "_PATH", "/system/bin/true")
            .putExtra(RUN + "_PENDING_INTENT", reply)
            .putExtra(RUN + "_BACKGROUND", true);
        return start(context, intent);
    }

    static int launch(Context context, int port, String ticket) {
        // Pass the ticket only on stdin, never in argv, the environment or the shell history.
        Intent intent = new Intent(RUN).setClassName(PACKAGE, SERVICE)
            .putExtra(RUN + "_PATH", context.getApplicationInfo().nativeLibraryDir + "/libpaxri_cli.so")
            .putExtra(RUN + "_ARGUMENTS", new String[]{"--termux-pty", Integer.toString(port)})
            .putExtra(RUN + "_STDIN", ticket)
            .putExtra(RUN + "_BACKGROUND", true);
        return start(context, intent);
    }

    // Some systems reject background launches by returning null without throwing.
    // Package discovery has already confirmed the service exists in this case.
    static final int START_FAILED = 3;

    private static int start(Context context, Intent intent) {
        int state = refresh(context);
        if (state < NEEDS_PERMISSION) return 1;
        if (state == NEEDS_PERMISSION) return 2;
        try {
            // A cold Termux process may be idle. RunCommandService promotes itself
            // to the foreground on creation and on each subsequent command.
            return context.startForegroundService(intent) == null ? START_FAILED : 0;
        } catch (SecurityException e) {
            return 2;
        } catch (IllegalStateException e) {
            return START_FAILED;
        }
    }
}
