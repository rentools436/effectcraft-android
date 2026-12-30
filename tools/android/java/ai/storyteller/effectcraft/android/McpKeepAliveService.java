package ai.storyteller.effectcraft.android;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.os.Build;
import android.os.IBinder;
import android.util.Log;

/**
 * Low-priority foreground service that keeps EffectCraft's process and embedded
 * HTTP/HTTPS MCP server alive when the user switches to an AI client (Antigravity,
 * Claude, browser, etc.). Stopped automatically when MCP stops or the task is removed.
 */
public class McpKeepAliveService extends Service {
    private static final String TAG = "McpKeepAliveService";
    private static final String CHANNEL_ID = "effectcraft_mcp_server";
    private static final int NOTIF_ID = 42050;
    public static final String ACTION_STOP = "ai.storyteller.effectcraft.android.ACTION_STOP_MCP";

    @Override
    public void onCreate() {
        super.onCreate();
        ensureChannel();
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent != null && ACTION_STOP.equals(intent.getAction())) {
            stopSelf();
            return START_NOT_STICKY;
        }
        try {
            Notification notification = buildNotification();
            if (Build.VERSION.SDK_INT >= 34) {
                startForeground(
                        NOTIF_ID,
                        notification,
                        ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE
                );
            } else {
                startForeground(NOTIF_ID, notification);
            }
        } catch (Throwable t) {
            Log.w(TAG, "startForeground failed; continuing without FGS", t);
            stopSelf();
        }
        return START_NOT_STICKY;
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    private void ensureChannel() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) {
            return;
        }
        try {
            NotificationManager nm = (NotificationManager) getSystemService(NOTIFICATION_SERVICE);
            if (nm == null) {
                return;
            }
            NotificationChannel channel = new NotificationChannel(
                    CHANNEL_ID,
                    "EffectCraft MCP Server",
                    NotificationManager.IMPORTANCE_LOW
            );
            channel.setDescription("Keeps the local/online HTTPS MCP server active in background");
            nm.createNotificationChannel(channel);
        } catch (Throwable t) {
            Log.w(TAG, "ensureChannel failed", t);
        }
    }

    private Notification buildNotification() {
        Intent launch = new Intent(this, EffectCraftActivity.class);
        launch.setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP | Intent.FLAG_ACTIVITY_CLEAR_TOP);
        int pendingFlags = Build.VERSION.SDK_INT >= Build.VERSION_CODES.M
                ? PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE
                : PendingIntent.FLAG_UPDATE_CURRENT;
        PendingIntent contentIntent = PendingIntent.getActivity(this, 0, launch, pendingFlags);

        Notification.Builder builder = (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O)
                ? new Notification.Builder(this, CHANNEL_ID)
                : new Notification.Builder(this);

        return builder
                .setContentTitle("EffectCraft MCP Server Running")
                .setContentText("Local/HTTPS MCP endpoint active for connected AI tools")
                .setSmallIcon(android.R.drawable.stat_sys_upload_done)
                .setContentIntent(contentIntent)
                .setOngoing(true)
                .build();
    }
}
