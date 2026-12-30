package ai.storyteller.effectcraft.android;

import android.Manifest;
import android.app.AlertDialog;
import android.app.NativeActivity;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.ContentResolver;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.widget.Toast;
import android.database.Cursor;
import android.graphics.Insets;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.provider.OpenableColumns;
import android.util.Log;
import android.view.DisplayCutout;
import android.view.View;
import android.view.Window;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.WindowManager;
import android.view.inputmethod.InputMethodManager;

import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.io.PrintWriter;
import java.io.StringWriter;
import java.lang.ref.WeakReference;
import java.nio.charset.StandardCharsets;
import java.text.SimpleDateFormat;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Date;
import java.util.List;
import java.util.Locale;
import java.util.TimeZone;
import java.util.concurrent.atomic.AtomicReference;

/**
 * Thin Android host Activity for EffectCraft (extends NativeActivity).
 *
 * Handles immersive fullscreen with display-cutout support, incoming VIEW intents
 * (copying content:// URIs safely into app-private imports/), Storage Access Framework
 * (SAF) document picker helpers, soft keyboard toggling, memory-pressure logging, and
 * native error dialogs.
 */
public class EffectCraftActivity extends NativeActivity {
    private static final String TAG = "EffectCraftActivity";
    private static final int REQ_OPEN_DOCUMENT = 42001;
    private static final int REQ_CREATE_DOCUMENT = 42002;
    private static final int REQ_MEDIA_PERMISSIONS = 42003;
    private static final long MAX_IMPORT_BYTES = 512L * 1024L * 1024L;
    private static final long PICK_POLL_INTERVAL_MS = 250L;

    private boolean mcpServiceRunning = false;
    private final Handler pickPollHandler = new Handler(Looper.getMainLooper());
    private final Runnable pickPollRunnable = new Runnable() {
        @Override
        public void run() {
            if (isFinishing() || isDestroyed()) {
                return;
            }
            try {
                File req = new File(new File(getFilesDir(), "imports"), ".request_pick_media");
                if (req.exists()) {
                    //noinspection ResultOfMethodCallIgnored
                    req.delete();
                    openGalleryPicker();
                }
                File configDir = new File(getFilesDir(), "config");
                File keepFlag = new File(configDir, ".mcp_keepalive");
                boolean wantService = keepFlag.exists();
                if (wantService != mcpServiceRunning) {
                    mcpServiceRunning = wantService;
                    Intent svc = new Intent(EffectCraftActivity.this, McpKeepAliveService.class);
                    if (wantService) {
                        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                            startForegroundService(svc);
                        } else {
                            startService(svc);
                        }
                    } else {
                        stopService(svc);
                    }
                }
                File copyFile = new File(configDir, ".mcp_copy");
                if (copyFile.exists()) {
                    byte[] raw = readAllBytes(copyFile);
                    //noinspection ResultOfMethodCallIgnored
                    copyFile.delete();
                    if (raw != null && raw.length > 0) {
                        String text = new String(raw, StandardCharsets.UTF_8);
                        ClipboardManager cm = (ClipboardManager) getSystemService(Context.CLIPBOARD_SERVICE);
                        if (cm != null) {
                            cm.setPrimaryClip(ClipData.newPlainText("EffectCraft MCP", text));
                            Toast.makeText(EffectCraftActivity.this, "Copied to clipboard", Toast.LENGTH_SHORT).show();
                        }
                    }
                }
            } catch (Throwable t) {
                Log.w(TAG, "background poll failed", t);
            }
            pickPollHandler.postDelayed(this, PICK_POLL_INTERVAL_MS);
        }
    };

    private static byte[] readAllBytes(File file) {
        try (InputStream in = new BufferedInputStream(new java.io.FileInputStream(file))) {
            java.io.ByteArrayOutputStream out = new java.io.ByteArrayOutputStream();
            byte[] buf = new byte[4096];
            int n;
            while ((n = in.read(buf)) >= 0) {
                out.write(buf, 0, n);
            }
            return out.toByteArray();
        } catch (IOException e) {
            return null;
        }
    }

    private static volatile boolean nativeLibLoaded = false;
    private static final AtomicReference<WeakReference<EffectCraftActivity>> currentActivity =
            new AtomicReference<>(new WeakReference<>(null));
    private static volatile boolean crashHandlerInstalled = false;
    private static volatile File fallbackLogsDir = null;

    static {
        try {
            // Register libeffectcraft_android.so with this ClassLoader so ART resolves
            // our native* JNI methods (NativeActivity's internal dlopen does not).
            System.loadLibrary("effectcraft_android");
            nativeLibLoaded = true;
        } catch (Throwable t) {
            Log.w(TAG, "System.loadLibrary(effectcraft_android) failed/deferred", t);
        }
    }

    private final AtomicReference<String> pendingOpenPath = new AtomicReference<>(null);
    private final AtomicReference<String> pendingSaveUri = new AtomicReference<>(null);

    private static native void nativePendingOpenDirty();
    private static native void nativePendingSaveDirty();
    private static native void nativeOnTrimMemory(int level);
    private static native void nativeDisplayCutoutInsets(int top, int bottom, int left, int right);
    private static native void nativeOnLifecycle(int state);

    private static void safeNativePendingOpenDirty() {
        try {
            if (!nativeLibLoaded) return;
            nativePendingOpenDirty();
        } catch (UnsatisfiedLinkError ignored) {}
    }

    private static void safeNativePendingSaveDirty() {
        try {
            if (!nativeLibLoaded) return;
            nativePendingSaveDirty();
        } catch (UnsatisfiedLinkError ignored) {}
    }

    private static void safeNativeOnTrimMemory(int level) {
        try {
            if (!nativeLibLoaded) return;
            nativeOnTrimMemory(level);
        } catch (UnsatisfiedLinkError ignored) {}
    }

    private static void safeNativeDisplayCutoutInsets(int top, int bottom, int left, int right) {
        try {
            if (!nativeLibLoaded) return;
            nativeDisplayCutoutInsets(top, bottom, left, right);
        } catch (UnsatisfiedLinkError ignored) {}
    }

    private static void safeNativeOnLifecycle(int state) {
        try {
            if (!nativeLibLoaded) return;
            nativeOnLifecycle(state);
        } catch (UnsatisfiedLinkError ignored) {}
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        currentActivity.set(new WeakReference<>(this));
        try {
            File ext = getExternalFilesDir("Logs");
            fallbackLogsDir = (ext != null) ? ext : new File(getFilesDir(), "logs");
        } catch (Throwable t) {
            try {
                File files = getFilesDir();
                if (files != null) {
                    fallbackLogsDir = new File(files, "logs");
                }
            } catch (Throwable ignored) {
            }
        }
        installUncaughtExceptionHandler();
        try {
            handleIncomingIntent(getIntent());
        } catch (Throwable t) {
            Log.w(TAG, "handleIncomingIntent failed", t);
        }
        super.onCreate(savedInstanceState);
        try {
            configureWindow();
        } catch (Throwable t) {
            Log.w(TAG, "configureWindow failed", t);
        }
        try {
            installCutoutListener();
        } catch (Throwable t) {
            Log.w(TAG, "installCutoutListener failed", t);
        }
        try {
            File configDir = new File(getFilesDir(), "config");
            if (!configDir.exists()) {
                //noinspection ResultOfMethodCallIgnored
                configDir.mkdirs();
            }
            String libDir = getApplicationInfo().nativeLibraryDir;
            if (libDir != null && !libDir.isEmpty()) {
                try (OutputStream out = new FileOutputStream(new File(configDir, "native_lib_dir.txt"))) {
                    out.write(libDir.getBytes(StandardCharsets.UTF_8));
                }
            }
        } catch (Throwable t) {
            Log.w(TAG, "failed to record nativeLibraryDir", t);
        }
        try {
            requestGalleryPermissionsIfNeeded();
        } catch (Throwable t) {
            Log.w(TAG, "requestGalleryPermissionsIfNeeded failed", t);
        }
    }

    private static synchronized void installUncaughtExceptionHandler() {
        if (crashHandlerInstalled) {
            return;
        }
        final Thread.UncaughtExceptionHandler previous = Thread.getDefaultUncaughtExceptionHandler();
        final Thread.UncaughtExceptionHandler handler = new Thread.UncaughtExceptionHandler() {
            @Override
            public void uncaughtException(Thread thread, Throwable throwable) {
                try {
                    String threadName = (thread != null) ? thread.getName() : "unknown";
                    String report = formatCrashReport(threadName, throwable);
                    Log.e(TAG, "Uncaught exception on thread " + threadName + "\n" + report, throwable);
                    writeCrashLog(report);
                    EffectCraftActivity act = currentActivity.get().get();
                    if (act != null && !act.isFinishing() && !act.isDestroyed()) {
                        final String summary = (throwable != null && throwable.getMessage() != null)
                                ? throwable.getClass().getSimpleName() + ": " + throwable.getMessage()
                                : String.valueOf(throwable);
                        try {
                            new Handler(Looper.getMainLooper()).post(() -> {
                                try {
                                    if (!act.isFinishing() && !act.isDestroyed()) {
                                        new AlertDialog.Builder(act)
                                                .setTitle("EffectCraft Crashed")
                                                .setMessage(summary + "\n\nCrash log saved to crash-java.log")
                                                .setPositiveButton(android.R.string.ok, null)
                                                .show();
                                    }
                                } catch (Throwable ignored) {
                                }
                            });
                        } catch (Throwable ignored) {
                        }
                    }
                } catch (Throwable secondary) {
                    try {
                        Log.e(TAG, "Crash handler failed", secondary);
                    } catch (Throwable ignored) {
                    }
                } finally {
                    if (previous != null && previous != this) {
                        previous.uncaughtException(thread, throwable);
                    }
                }
            }
        };
        Thread.setDefaultUncaughtExceptionHandler(handler);
        crashHandlerInstalled = true;
    }

    private static File resolveLogsDir() {
        EffectCraftActivity act = currentActivity.get().get();
        if (act != null) {
            try {
                File ext = act.getExternalFilesDir("Logs");
                if (ext != null) {
                    return ext;
                }
            } catch (Throwable ignored) {
            }
        }
        File fallback = fallbackLogsDir;
        if (fallback != null) {
            return fallback;
        }
        if (act != null) {
            try {
                File files = act.getFilesDir();
                if (files != null) {
                    return new File(files, "logs");
                }
            } catch (Throwable ignored) {
            }
        }
        return null;
    }

    private static String formatCrashReport(String threadName, Throwable throwable) {
        SimpleDateFormat fmt = new SimpleDateFormat("yyyy-MM-dd'T'HH:mm:ss.SSS'Z'", Locale.US);
        fmt.setTimeZone(TimeZone.getTimeZone("UTC"));
        String timestamp = fmt.format(new Date());

        StringWriter sw = new StringWriter();
        PrintWriter pw = new PrintWriter(sw);
        if (throwable != null) {
            throwable.printStackTrace(pw);
        } else {
            pw.println("<null throwable>");
        }
        pw.flush();

        StringBuilder sb = new StringBuilder(1024);
        sb.append("timestamp=").append(timestamp).append('\n');
        sb.append("device=").append(Build.MANUFACTURER).append(' ').append(Build.MODEL).append('\n');
        sb.append("sdk_int=").append(Build.VERSION.SDK_INT).append('\n');
        sb.append("abis=").append(Arrays.toString(Build.SUPPORTED_ABIS)).append('\n');
        sb.append("thread=").append(threadName).append('\n');
        sb.append("stack_trace:\n").append(sw.toString());
        return sb.toString();
    }

    private static void writeCrashLog(String report) {
        byte[] bytes = report.getBytes(StandardCharsets.UTF_8);
        File logsDir = resolveLogsDir();
        if (writeCrashLogToDir(logsDir, bytes)) {
            return;
        }
        EffectCraftActivity act = currentActivity.get().get();
        if (act != null) {
            try {
                File files = act.getFilesDir();
                if (files != null) {
                    writeCrashLogToDir(new File(files, "logs"), bytes);
                }
            } catch (Throwable ignored) {
            }
        }
    }

    private static boolean writeCrashLogToDir(File dir, byte[] bytes) {
        if (dir == null) {
            return false;
        }
        try {
            if (!dir.exists() && !dir.mkdirs()) {
                return false;
            }
            File crashFile = new File(dir, "crash-java.log");
            try (OutputStream out = new FileOutputStream(crashFile, false)) {
                out.write(bytes);
                out.flush();
            }
            return true;
        } catch (Throwable t) {
            try {
                Log.e(TAG, "Failed to write crash-java.log in " + dir, t);
            } catch (Throwable ignored) {
            }
            return false;
        }
    }

    @Override
    protected void onDestroy() {
        WeakReference<EffectCraftActivity> ref = currentActivity.get();
        if (ref != null && ref.get() == this) {
            currentActivity.compareAndSet(ref, new WeakReference<>(null));
        }
        // winit 0.30 ignores Android's MainEvent::Destroy, so calling
        // NativeActivity's super.onDestroy() deadlocks the UI thread forever in
        // android-activity's notify_destroyed() waiting for android_main to
        // stop. All config changes are declared in AndroidManifest.xml, so
        // onDestroy only runs on real Activity teardown — terminate the process
        // cleanly so the next launch always starts fresh.
        android.os.Process.killProcess(android.os.Process.myPid());
        System.exit(0);
    }

    @Override
    protected void onResume() {
        super.onResume();
        safeNativeOnLifecycle(0);
        pickPollHandler.removeCallbacks(pickPollRunnable);
        pickPollHandler.postDelayed(pickPollRunnable, PICK_POLL_INTERVAL_MS);
    }

    @Override
    protected void onPause() {
        pickPollHandler.removeCallbacks(pickPollRunnable);
        safeNativeOnLifecycle(1);
        super.onPause();
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        try {
            handleIncomingIntent(intent);
        } catch (Throwable t) {
            Log.w(TAG, "handleIncomingIntent failed in onNewIntent", t);
        }
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (hasFocus) {
            try {
                applyImmersiveMode();
            } catch (Throwable t) {
                Log.w(TAG, "applyImmersiveMode failed in onWindowFocusChanged", t);
            }
        }
    }

    @Override
    @SuppressWarnings("deprecation")
    public void onTrimMemory(int level) {
        super.onTrimMemory(level);
        // Ignore TRIM_MEMORY_UI_HIDDEN (20) and TRIM_MEMORY_BACKGROUND (40), which
        // fire on every normal app switch even when plenty of RAM is free.
        if (level == TRIM_MEMORY_UI_HIDDEN || level == TRIM_MEMORY_BACKGROUND) {
            return;
        }
        Log.w(TAG, "onTrimMemory level=" + level);
        safeNativeOnTrimMemory(level);
    }

    private void installCutoutListener() {
        try {
            Window window = getWindow();
            if (window == null || window.getDecorView() == null) {
                return;
            }
            window.getDecorView().setOnApplyWindowInsetsListener((view, insets) -> {
                try {
                    int top = 0, bottom = 0, left = 0, right = 0;
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                        Insets cutout = insets.getInsets(WindowInsets.Type.displayCutout());
                        top = cutout.top;
                        bottom = cutout.bottom;
                        left = cutout.left;
                        right = cutout.right;
                    } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                        DisplayCutout dc = insets.getDisplayCutout();
                        if (dc != null) {
                            top = dc.getSafeInsetTop();
                            bottom = dc.getSafeInsetBottom();
                            left = dc.getSafeInsetLeft();
                            right = dc.getSafeInsetRight();
                        }
                    }
                    safeNativeDisplayCutoutInsets(top, bottom, left, right);
                } catch (Throwable t) {
                    Log.w(TAG, "onApplyWindowInsets cutout handling failed", t);
                }
                return view.onApplyWindowInsets(insets);
            });
        } catch (Throwable t) {
            Log.w(TAG, "installCutoutListener failed", t);
        }
    }

    private void configureWindow() {
        try {
            Window window = getWindow();
            if (window == null) {
                return;
            }
            window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                WindowManager.LayoutParams attrs = window.getAttributes();
                attrs.layoutInDisplayCutoutMode =
                        WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES;
                window.setAttributes(attrs);
            }
            applyImmersiveMode();
        } catch (Throwable t) {
            Log.w(TAG, "configureWindow failed", t);
        }
    }

    @SuppressWarnings("deprecation")
    private void applyImmersiveMode() {
        try {
            Window window = getWindow();
            if (window == null) {
                return;
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                window.setDecorFitsSystemWindows(false);
                WindowInsetsController controller = window.getInsetsController();
                if (controller != null) {
                    controller.hide(WindowInsets.Type.statusBars() | WindowInsets.Type.navigationBars());
                    controller.setSystemBarsBehavior(
                            WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE);
                }
            } else {
                int flags = View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY
                        | View.SYSTEM_UI_FLAG_LAYOUT_STABLE
                        | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
                        | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                        | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                        | View.SYSTEM_UI_FLAG_FULLSCREEN;
                View decor = window.getDecorView();
                if (decor != null) {
                    decor.setSystemUiVisibility(flags);
                }
            }
        } catch (Throwable t) {
            Log.w(TAG, "applyImmersiveMode failed", t);
        }
    }

    private void requestGalleryPermissionsIfNeeded() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.M) {
            return;
        }
        List<String> needed = new ArrayList<>();
        if (Build.VERSION.SDK_INT >= 34) {
            if (checkSelfPermission(Manifest.permission.READ_MEDIA_VIDEO) != PackageManager.PERMISSION_GRANTED
                    && checkSelfPermission(Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED) != PackageManager.PERMISSION_GRANTED) {
                needed.add(Manifest.permission.READ_MEDIA_VIDEO);
                needed.add(Manifest.permission.READ_MEDIA_IMAGES);
                needed.add(Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED);
            }
            if (checkSelfPermission(Manifest.permission.READ_MEDIA_AUDIO) != PackageManager.PERMISSION_GRANTED) {
                needed.add(Manifest.permission.READ_MEDIA_AUDIO);
            }
        } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            if (checkSelfPermission(Manifest.permission.READ_MEDIA_VIDEO) != PackageManager.PERMISSION_GRANTED) {
                needed.add(Manifest.permission.READ_MEDIA_VIDEO);
            }
            if (checkSelfPermission(Manifest.permission.READ_MEDIA_IMAGES) != PackageManager.PERMISSION_GRANTED) {
                needed.add(Manifest.permission.READ_MEDIA_IMAGES);
            }
            if (checkSelfPermission(Manifest.permission.READ_MEDIA_AUDIO) != PackageManager.PERMISSION_GRANTED) {
                needed.add(Manifest.permission.READ_MEDIA_AUDIO);
            }
        } else if (checkSelfPermission(Manifest.permission.READ_EXTERNAL_STORAGE) != PackageManager.PERMISSION_GRANTED) {
            needed.add(Manifest.permission.READ_EXTERNAL_STORAGE);
        }
        if (!needed.isEmpty()) {
            requestPermissions(needed.toArray(new String[0]), REQ_MEDIA_PERMISSIONS);
        }
    }

    private void stageUris(List<Uri> uris) {
        if (uris == null || uris.isEmpty()) {
            return;
        }
        StringBuilder paths = new StringBuilder();
        String lastPath = null;
        for (Uri uri : uris) {
            if (uri == null) {
                continue;
            }
            String localPath = copyUriToImports(uri);
            if (localPath != null) {
                if (paths.length() > 0) {
                    paths.append('\n');
                }
                paths.append(localPath);
                lastPath = localPath;
            }
        }
        if (paths.length() > 0) {
            pendingOpenPath.set(lastPath);
            writeSignalFile(".pending_open", paths.toString());
            safeNativePendingOpenDirty();
            Log.i(TAG, "staged media/documents:\n" + paths);
        }
    }

    private void handleIncomingIntent(Intent intent) {
        if (intent == null) {
            return;
        }
        String action = intent.getAction();
        List<Uri> uris = new ArrayList<>();
        if (Intent.ACTION_VIEW.equals(action) && intent.getData() != null) {
            uris.add(intent.getData());
        } else if (Intent.ACTION_SEND.equals(action)) {
            Uri stream = getParcelableExtraCompat(intent, Intent.EXTRA_STREAM);
            if (stream != null) {
                uris.add(stream);
            }
        } else if (Intent.ACTION_SEND_MULTIPLE.equals(action)) {
            ArrayList<Uri> list = getParcelableArrayListExtraCompat(intent, Intent.EXTRA_STREAM);
            if (list != null) {
                uris.addAll(list);
            }
        }
        stageUris(uris);
    }

    @SuppressWarnings("deprecation")
    private static Uri getParcelableExtraCompat(Intent intent, String key) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            return intent.getParcelableExtra(key, Uri.class);
        }
        return intent.getParcelableExtra(key);
    }

    @SuppressWarnings("deprecation")
    private static ArrayList<Uri> getParcelableArrayListExtraCompat(Intent intent, String key) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            return intent.getParcelableArrayListExtra(key, Uri.class);
        }
        return intent.getParcelableArrayListExtra(key);
    }

    /** Opens the multi-select system Gallery/Files picker for videos, photos, audio, and Lottie JSON. */
    public void openGalleryPicker() {
        runOnUiThread(() -> {
            try {
                Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT);
                intent.addCategory(Intent.CATEGORY_OPENABLE);
                intent.setType("*/*");
                intent.putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true);
                intent.putExtra(Intent.EXTRA_MIME_TYPES, new String[]{
                        "video/*",
                        "image/*",
                        "audio/*",
                        "application/json",
                        "application/octet-stream"
                });
                startActivityForResult(intent, REQ_OPEN_DOCUMENT);
            } catch (Exception e) {
                Log.e(TAG, "openGalleryPicker failed", e);
                showAlert("Gallery Picker Error", e.getMessage());
            }
        });
    }

    /** Returns and clears the last file staged via ACTION_VIEW or ACTION_OPEN_DOCUMENT. */
    public String consumePendingOpenPath() {
        return pendingOpenPath.getAndSet(null);
    }

    /** Returns and clears the last document URI chosen via ACTION_CREATE_DOCUMENT. */
    public String consumePendingSaveUri() {
        return pendingSaveUri.getAndSet(null);
    }

    /** Launches the Android SAF document picker for importing projects or media. */
    public void openDocumentPicker(String mimeType) {
        final String mime = (mimeType == null || mimeType.isEmpty()) ? "*/*" : mimeType;
        runOnUiThread(() -> {
            try {
                Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT);
                intent.addCategory(Intent.CATEGORY_OPENABLE);
                intent.setType(mime);
                startActivityForResult(intent, REQ_OPEN_DOCUMENT);
            } catch (Exception e) {
                Log.e(TAG, "openDocumentPicker failed", e);
                showAlert("File Picker Error", e.getMessage());
            }
        });
    }

    /** Launches the Android SAF create-document picker for exporting projects or renders. */
    public void createDocumentPicker(String defaultName, String mimeType) {
        final String name = (defaultName == null || defaultName.isEmpty()) ? "project.ecproj" : defaultName;
        final String mime = (mimeType == null || mimeType.isEmpty()) ? "application/octet-stream" : mimeType;
        runOnUiThread(() -> {
            try {
                Intent intent = new Intent(Intent.ACTION_CREATE_DOCUMENT);
                intent.addCategory(Intent.CATEGORY_OPENABLE);
                intent.setType(mime);
                intent.putExtra(Intent.EXTRA_TITLE, name);
                startActivityForResult(intent, REQ_CREATE_DOCUMENT);
            } catch (Exception e) {
                Log.e(TAG, "createDocumentPicker failed", e);
                showAlert("Save Picker Error", e.getMessage());
            }
        });
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (resultCode != RESULT_OK || data == null) {
            return;
        }
        if (requestCode == REQ_OPEN_DOCUMENT) {
            List<Uri> uris = new ArrayList<>();
            ClipData clip = data.getClipData();
            if (clip != null && clip.getItemCount() > 0) {
                for (int i = 0; i < clip.getItemCount(); i++) {
                    Uri u = clip.getItemAt(i).getUri();
                    if (u != null) {
                        uris.add(u);
                    }
                }
            } else if (data.getData() != null) {
                uris.add(data.getData());
            }
            stageUris(uris);
        } else if (requestCode == REQ_CREATE_DOCUMENT && data.getData() != null) {
            String uriStr = data.getData().toString();
            pendingSaveUri.set(uriStr);
            writeSignalFile(".pending_save_uri", uriStr);
            safeNativePendingSaveDirty();
        }
    }

    /** Shows or hides the Android soft keyboard over the NativeActivity window. */
    public void setSoftKeyboardVisible(boolean visible) {
        runOnUiThread(() -> {
            InputMethodManager imm = (InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
            View decor = getWindow() != null ? getWindow().getDecorView() : null;
            if (imm == null || decor == null) {
                return;
            }
            if (visible) {
                decor.requestFocus();
                imm.showSoftInput(decor, InputMethodManager.SHOW_IMPLICIT);
            } else {
                imm.hideSoftInputFromWindow(decor.getWindowToken(), 0);
            }
        });
    }

    /** Displays a simple modal dialog (used for startup or fatal recovery notices). */
    public void showAlert(String title, String message) {
        final String t = (title == null) ? "EffectCraft" : title;
        final String m = (message == null) ? "An unexpected error occurred." : message;
        runOnUiThread(() -> {
            if (isFinishing() || isDestroyed()) {
                return;
            }
            new AlertDialog.Builder(this)
                    .setTitle(t)
                    .setMessage(m)
                    .setPositiveButton(android.R.string.ok, null)
                    .show();
        });
    }

    private void writeSignalFile(String fileName, String value) {
        File importsDir = new File(getFilesDir(), "imports");
        if (!importsDir.exists() && !importsDir.mkdirs()) {
            return;
        }
        File tmp = new File(importsDir, fileName + ".tmp");
        File target = new File(importsDir, fileName);
        try (OutputStream out = new FileOutputStream(tmp)) {
            out.write(value.getBytes(StandardCharsets.UTF_8));
        } catch (IOException e) {
            Log.e(TAG, "failed to write signal file " + fileName, e);
            return;
        }
        if (!tmp.renameTo(target)) {
            Log.w(TAG, "failed to atomically rename signal file " + fileName);
        }
    }

    private String copyUriToImports(Uri uri) {
        if ("file".equals(uri.getScheme()) && uri.getPath() != null) {
            return uri.getPath();
        }
        ContentResolver resolver = getContentResolver();
        String name = sanitizeFileName(queryDisplayName(resolver, uri));
        File importsDir = new File(getFilesDir(), "imports");
        if (!importsDir.exists() && !importsDir.mkdirs()) {
            Log.e(TAG, "failed to create imports directory: " + importsDir);
            return null;
        }
        File outFile = new File(importsDir, name);
        try (InputStream raw = resolver.openInputStream(uri)) {
            if (raw == null) {
                return null;
            }
            try (InputStream in = new BufferedInputStream(raw);
                 OutputStream out = new BufferedOutputStream(new FileOutputStream(outFile))) {
                byte[] buf = new byte[64 * 1024];
                long total = 0L;
                int n;
                while ((n = in.read(buf)) >= 0) {
                    total += n;
                    if (total > MAX_IMPORT_BYTES) {
                        throw new IOException("import exceeds 512 MiB safety limit");
                    }
                    out.write(buf, 0, n);
                }
            }
            return outFile.getAbsolutePath();
        } catch (IOException e) {
            Log.e(TAG, "failed to copy URI into imports/", e);
            if (outFile.exists()) {
                //noinspection ResultOfMethodCallIgnored
                outFile.delete();
            }
            return null;
        }
    }

    private String queryDisplayName(ContentResolver resolver, Uri uri) {
        try (Cursor cursor = resolver.query(uri, new String[]{OpenableColumns.DISPLAY_NAME}, null, null, null)) {
            if (cursor != null && cursor.moveToFirst()) {
                String display = cursor.getString(0);
                if (display != null && !display.trim().isEmpty()) {
                    return display.trim();
                }
            }
        } catch (Exception e) {
            Log.w(TAG, "could not query display name for " + uri, e);
        }
        String last = uri.getLastPathSegment();
        return (last == null || last.isEmpty()) ? ("import-" + System.currentTimeMillis()) : last;
    }

    private static String sanitizeFileName(String raw) {
        String base = raw.replace('\\', '/');
        int slash = base.lastIndexOf('/');
        if (slash >= 0) {
            base = base.substring(slash + 1);
        }
        base = base.replaceAll("[^A-Za-z0-9._-]", "_");
        if (base.isEmpty() || ".".equals(base) || "..".equals(base)) {
            return "import-" + System.currentTimeMillis();
        }
        return base;
    }
}
