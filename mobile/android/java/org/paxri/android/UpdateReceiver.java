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
                    Toast.makeText(app, "Allow installs from Paxri, then tap Install update again.",
                                   Toast.LENGTH_LONG).show();
                    Intent settings = new Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:" + name));
                    if (settings.resolveActivity(pm) != null) app.startActivity(settings);
                });
                return;
            }
            PackageInstaller.SessionParams params = new PackageInstaller.SessionParams(
                    PackageInstaller.SessionParams.MODE_FULL_INSTALL);
            params.setAppPackageName(name);
            params.setSize(apk.length());
            if (Build.VERSION.SDK_INT >= 31) {
                params.setRequireUserAction(PackageInstaller.SessionParams.USER_ACTION_NOT_REQUIRED);
            }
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
                context.startActivity(confirm.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
                return;
            }
        }
        if (status != PackageInstaller.STATUS_SUCCESS) {
            Toast.makeText(context, "Update was not installed. You can retry from Settings.", Toast.LENGTH_LONG).show();
        }
    }
}
