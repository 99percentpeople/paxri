package org.paxri.android;

import android.app.Activity;
import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageInfo;
import android.content.pm.PackageInstaller;
import android.content.pm.PackageManager;
import android.net.Uri;
import android.os.Build;
import android.provider.Settings;
import android.widget.Toast;
import java.io.File;
import java.io.FileInputStream;
import java.io.OutputStream;
import java.util.Arrays;

public final class UpdateReceiver extends BroadcastReceiver {
    // Called from a native worker only after verifying both the update signature and APK digest.
    static void install(Activity app, String path) {
        PackageManager pm = app.getPackageManager();
        String name = app.getPackageName();
        int id = -1;
        PackageInstaller installer = pm.getPackageInstaller();
        try {
            File apk = new File(path);
            PackageInfo current = pm.getPackageInfo(name, PackageManager.GET_SIGNING_CERTIFICATES);
            PackageInfo next = pm.getPackageArchiveInfo(path, PackageManager.GET_SIGNING_CERTIFICATES);
            if (!apk.getCanonicalFile().getParentFile().equals(app.getFilesDir().getCanonicalFile())
                    || next == null || !name.equals(next.packageName)
                    || next.getLongVersionCode() < current.getLongVersionCode()
                    || !Arrays.equals(current.signingInfo.getApkContentsSigners(),
                                     next.signingInfo.getApkContentsSigners())) {
                throw new IllegalArgumentException("The APK must match the installed app and signing key.");
            }
            if (!pm.canRequestPackageInstalls()) {
                app.runOnUiThread(() -> {
                    Toast.makeText(app, "Allow installs from Paxri, then tap Install again.",
                                   Toast.LENGTH_LONG).show();
                    Intent settings = new Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:" + name));
                    try {
                        app.startActivity(settings);
                    } catch (android.content.ActivityNotFoundException | SecurityException ignored) {
                        // The user can still grant permission in system settings.
                    }
                });
                return;
            }
            PackageInstaller.SessionParams params = new PackageInstaller.SessionParams(
                    PackageInstaller.SessionParams.MODE_FULL_INSTALL);
            params.setAppPackageName(name);
            params.setSize(apk.length());
            id = installer.createSession(params);
            try (PackageInstaller.Session session = installer.openSession(id)) {
                try (FileInputStream input = new FileInputStream(apk);
                     OutputStream output = session.openWrite("base.apk", 0, apk.length())) {
                    byte[] buffer = new byte[65536];
                    int count;
                    while ((count = input.read(buffer)) != -1) output.write(buffer, 0, count);
                    session.fsync(output);
                }
                int flags = PendingIntent.FLAG_UPDATE_CURRENT;
                if (Build.VERSION.SDK_INT >= 31) flags |= PendingIntent.FLAG_MUTABLE;
                PendingIntent result = PendingIntent.getBroadcast(app, id, new Intent(app, UpdateReceiver.class), flags);
                session.commit(result.getIntentSender());
            }
        } catch (Exception error) {
            if (id >= 0) {
                try { installer.abandonSession(id); } catch (RuntimeException ignored) {}
            }
            app.runOnUiThread(() -> Toast.makeText(app, "Update failed. " + error.getMessage(), Toast.LENGTH_LONG).show());
        }
    }

    @Override public void onReceive(Context context, Intent intent) {
        int status = intent.getIntExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_FAILURE);
        if (status == PackageInstaller.STATUS_PENDING_USER_ACTION) {
            @SuppressWarnings("deprecation")
            Intent confirm = Build.VERSION.SDK_INT >= 33
                    ? intent.getParcelableExtra(Intent.EXTRA_INTENT, Intent.class)
                    : intent.getParcelableExtra(Intent.EXTRA_INTENT);
            if (confirm != null) {
                try {
                    context.startActivity(confirm.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
                    return;
                } catch (android.content.ActivityNotFoundException | SecurityException ignored) {
                    // Show a retry hint below if the system installer cannot open.
                }
            }
        }
        if (status != PackageInstaller.STATUS_SUCCESS) {
            Toast.makeText(context, failure(status) + " Retry in About Paxri.", Toast.LENGTH_LONG).show();
        }
    }

    private static String failure(int status) {
        switch (status) {
            case PackageInstaller.STATUS_PENDING_USER_ACTION: return "Could not open the Android installer.";
            case PackageInstaller.STATUS_FAILURE_ABORTED: return "Installation canceled.";
            case PackageInstaller.STATUS_FAILURE_BLOCKED: return "Android blocked the installation.";
            case PackageInstaller.STATUS_FAILURE_STORAGE: return "Check available storage.";
            case PackageInstaller.STATUS_FAILURE_CONFLICT: return "The APK conflicts with an installed app.";
            case PackageInstaller.STATUS_FAILURE_INVALID: return "Android rejected the APK.";
            default: return "Android could not install the update (status " + status + ").";
        }
    }
}
