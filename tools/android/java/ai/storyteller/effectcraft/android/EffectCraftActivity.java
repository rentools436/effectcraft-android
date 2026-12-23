package ai.storyteller.effectcraft.android;

import android.app.AlertDialog;
import android.app.NativeActivity;
import android.content.ContentResolver;
import android.content.Intent;
import android.database.Cursor;
import android.graphics.Insets;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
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
import java.nio.charset.StandardCharsets;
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
    private static final long MAX_IMPORT_BYTES = 512L * 1024L * 1024L;

    private final AtomicReference<String> pendingOpenPath = new AtomicReference<>(null);
    private final AtomicReference<String> pendingSaveUri = new AtomicReference<>(null);

    private static native void nativePendingOpenDirty();
    private static native void nativePendingSaveDirty();
    private static native void nativeOnTrimMemory(int level);
    private static native void nativeDisplayCutoutInsets(int top, int bottom, int left, int right);
    private static native void nativeOnLifecycle(int state);

    private static void safeNativePendingOpenDirty() {
        try { nativePendingOpenDirty(); } catch (UnsatisfiedLinkError ignored) {}
    }

    private static void safeNativePendingSaveDirty() {
        try { nativePendingSaveDirty(); } catch (UnsatisfiedLinkError ignored) {}
    }

    private static void safeNativeOnTrimMemory(int level) {
        try { nativeOnTrimMemory(level); } catch (UnsatisfiedLinkError ignored) {}
    }

    private static void safeNativeDisplayCutoutInsets(int top, int bottom, int left, int right) {
        try { nativeDisplayCutoutInsets(top, bottom, left, right); } catch (UnsatisfiedLinkError ignored) {}
    }

    private static void safeNativeOnLifecycle(int state) {
        try { nativeOnLifecycle(state); } catch (UnsatisfiedLinkError ignored) {}
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        configureWindow();
        installCutoutListener();
        handleIncomingIntent(getIntent());
    }

    @Override
    protected void onResume() {
        super.onResume();
        safeNativeOnLifecycle(0);
    }

    @Override
    protected void onPause() {
        safeNativeOnLifecycle(1);
        super.onPause();
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        handleIncomingIntent(intent);
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (hasFocus) {
            applyImmersiveMode();
        }
    }

    @Override
    public void onTrimMemory(int level) {
        super.onTrimMemory(level);
        Log.w(TAG, "onTrimMemory level=" + level);
        safeNativeOnTrimMemory(level);
    }

    private void installCutoutListener() {
        Window window = getWindow();
        if (window == null || window.getDecorView() == null) {
            return;
        }
        window.getDecorView().setOnApplyWindowInsetsListener((view, insets) -> {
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
            return view.onApplyWindowInsets(insets);
        });
    }

    private void configureWindow() {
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
    }

    private void applyImmersiveMode() {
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
            @SuppressWarnings("deprecation")
            int flags = View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY
                    | View.SYSTEM_UI_FLAG_LAYOUT_STABLE
                    | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
                    | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                    | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                    | View.SYSTEM_UI_FLAG_FULLSCREEN;
            @SuppressWarnings("deprecation")
            View decor = window.getDecorView();
            if (decor != null) {
                decor.setSystemUiVisibility(flags);
            }
        }
    }

    private void handleIncomingIntent(Intent intent) {
        if (intent == null) {
            return;
        }
        String action = intent.getAction();
        Uri data = intent.getData();
        if (!Intent.ACTION_VIEW.equals(action) || data == null) {
            return;
        }
        String localPath = copyUriToImports(data);
        if (localPath != null) {
            pendingOpenPath.set(localPath);
            writeSignalFile(".pending_open", localPath);
            safeNativePendingOpenDirty();
            Log.i(TAG, "staged incoming document: " + localPath);
        }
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
        if (resultCode != RESULT_OK || data == null || data.getData() == null) {
            return;
        }
        Uri uri = data.getData();
        if (requestCode == REQ_OPEN_DOCUMENT) {
            String localPath = copyUriToImports(uri);
            if (localPath != null) {
                pendingOpenPath.set(localPath);
                writeSignalFile(".pending_open", localPath);
                safeNativePendingOpenDirty();
            }
        } else if (requestCode == REQ_CREATE_DOCUMENT) {
            String uriStr = uri.toString();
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
