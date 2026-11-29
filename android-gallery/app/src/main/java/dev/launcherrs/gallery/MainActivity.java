package dev.launcherrs.gallery;

import android.Manifest;
import android.app.NativeActivity;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.database.ContentObserver;
import android.hardware.biometrics.BiometricManager;
import android.hardware.biometrics.BiometricPrompt;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.CancellationSignal;
import android.os.Environment;
import android.os.Handler;
import android.os.Looper;
import android.provider.MediaStore;
import android.provider.Settings;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyPermanentlyInvalidatedException;
import android.security.keystore.KeyProperties;
import android.text.Editable;
import android.text.InputType;
import android.text.Selection;
import android.text.SpannableStringBuilder;
import android.view.KeyEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.WindowManager;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;

import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.security.KeyStore;
import java.util.ArrayList;
import java.util.Arrays;

import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

/** Android needs a Java class to start. All logic and drawing live in Rust
 *  (libgallery); this only passes Android's events to Rust and does the few
 *  things Android only allows from Java. Rust calls the public methods. */
public class MainActivity extends NativeActivity {
    static { System.loadLibrary("gallery"); } // so Java finds the native methods

    private ContentObserver observer;
    private Player player;
    private static final int ASK_ACCESS = 1;
    private static final String VAULT_BIO_ALIAS = "holo_vault_bio_key_v1";
    private static final String VAULT_BIO_FILE = "vault_bio.bin";
    private volatile boolean biometricPromptActive = false;
    /** Search / Vault password: an invisible text box the keyboard types into; Rust draws it. */
    private View input;
    private final Editable text = new SpannableStringBuilder();

    @Override protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        // Bar sizes straight from Android: from Android 15 apps are drawn
        // under the bars, so the content area no longer shows them.
        getWindow().getDecorView().setOnApplyWindowInsetsListener((v, insets) -> {
            if (Build.VERSION.SDK_INT >= 30) {
                android.graphics.Insets i = insets.getInsets(
                        android.view.WindowInsets.Type.systemBars() | android.view.WindowInsets.Type.displayCutout());
                onInsets(i.top, i.bottom, i.left, i.right);
                onKeyboard(insets.getInsets(android.view.WindowInsets.Type.ime()).bottom);
            } else {
                onInsets(insets.getStableInsetTop(), insets.getStableInsetBottom(),
                        insets.getStableInsetLeft(), insets.getStableInsetRight());
            }
            return v.onApplyWindowInsets(insets);
        });
        reportAccess();
        input = new View(this) {
            @Override public boolean onCheckIsTextEditor() { return true; }
            @Override public InputConnection onCreateInputConnection(EditorInfo info) {
                info.inputType = InputType.TYPE_CLASS_TEXT;
                info.imeOptions = EditorInfo.IME_ACTION_SEARCH | EditorInfo.IME_FLAG_NO_FULLSCREEN;
                return new Bridge(this, text);
            }
        };
        input.setFocusableInTouchMode(true);
        addContentView(input, new ViewGroup.LayoutParams(1, 1));
        // Android 13+: Back (gesture or button) comes here instead of as a
        // key press; Rust decides what it closes. Without this, Android 16
        // closes the whole app on a back swipe.
        if (Build.VERSION.SDK_INT >= 33) {
            getOnBackInvokedDispatcher().registerOnBackInvokedCallback(
                    android.window.OnBackInvokedDispatcher.PRIORITY_DEFAULT, MainActivity::onBack);
        }
        Updater.onUpdate(Updater.IDLE, Updater.myVersion(this), 0);
        // A rebuilt activity has already shown this one.
        if (savedInstanceState == null) deliver(getIntent());
    }

    @Override protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        deliver(intent);
    }

    // Called from Rust (settings).
    public void checkForUpdate() { runOnUiThread(() -> Updater.check(this)); }
    public void installUpdate() { runOnUiThread(() -> Updater.install(this)); }

    /** Android 12+: the page where the owner lets us delete, restore and
     *  favourite without a confirm box each time. */
    /** Android 10+: keep the system's edge swipes (Back) off these areas,
     *  given as x, y, w, h groups in screen pixels; empty clears them. */
    public void setGestureExclusion(int[] r) {
        if (Build.VERSION.SDK_INT < 29) return;
        java.util.ArrayList<android.graphics.Rect> list = new java.util.ArrayList<>();
        for (int i = 0; i + 3 < r.length; i += 4) list.add(new android.graphics.Rect(r[i], r[i + 1], r[i] + r[i + 2], r[i + 1] + r[i + 3]));
        runOnUiThread(() -> getWindow().getDecorView().setSystemGestureExclusionRects(list));
    }

    public void openManageMedia() {
        if (Build.VERSION.SDK_INT < 31) return;
        try {
            startActivity(new Intent(android.provider.Settings.ACTION_REQUEST_MANAGE_MEDIA,
                    Uri.parse("package:" + getPackageName())));
        } catch (Exception e) { /* no such page on this phone */ }
    }

    /** "Open with" from another app: hand the link to Rust. */
    private void deliver(Intent i) {
        if (i == null || i.getData() == null) return;
        String a = i.getAction();
        if (!Intent.ACTION_VIEW.equals(a) && !"android.provider.action.REVIEW".equals(a)
                && !"android.provider.action.REVIEW_SECURE".equals(a)) return;
        Uri u = i.getData();
        String mime = i.getType();
        if (mime == null) {
            try { mime = getContentResolver().getType(u); } catch (Exception e) { mime = null; }
        }
        if (mime == null) {
            String ext = android.webkit.MimeTypeMap.getFileExtensionFromUrl(u.toString());
            mime = ext == null ? null : android.webkit.MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext.toLowerCase());
        }
        // Its name, size and date, where the other app says.
        String name = u.getLastPathSegment();
        long size = 0, modified = 0;
        try (android.database.Cursor c = getContentResolver().query(u, null, null, null, null)) {
            if (c != null && c.moveToFirst()) {
                int n = c.getColumnIndex(android.provider.OpenableColumns.DISPLAY_NAME);
                int s = c.getColumnIndex(android.provider.OpenableColumns.SIZE);
                int m = c.getColumnIndex("last_modified");
                if (n >= 0 && !c.isNull(n)) name = c.getString(n);
                if (s >= 0 && !c.isNull(s)) size = c.getLong(s);
                if (m >= 0 && !c.isNull(m)) modified = c.getLong(m);
            }
        } catch (Exception e) { /* a plain file link: no answers */ }
        if (name != null && name.contains("/")) name = name.substring(name.lastIndexOf('/') + 1);
        Thumbs.foreign = u;
        onOpen(u.toString(), mime == null ? "" : mime, name == null ? "" : name, size, modified);
    }

    @Override protected void onStart() {
        super.onStart();
        observer = new ContentObserver(new Handler(Looper.getMainLooper())) {
            @Override public void onChange(boolean selfChange) { onLibraryChanged(); }
            // Android files away the thumbnails we ask for and announces each
            // one; those are not changes to the library.
            @Override public void onChange(boolean selfChange, Uri uri) {
                if (uri != null && uri.getPath() != null && uri.getPath().contains("thumbnails")) return;
                onLibraryChanged();
            }
        };
        // The whole media store: Android 9 announces new pictures under
        // images/, not file/, so listening on the file list alone misses them.
        getContentResolver().registerContentObserver(Uri.parse("content://media"), true, observer);
        // Anything may have changed while we were away.
        onLibraryChanged();
    }

    @Override protected void onStop() {
        if (observer != null) getContentResolver().unregisterContentObserver(observer);
        observer = null;
        super.onStop();
    }

    /** Going to the background pauses a video; it keeps its place. */
    @Override protected void onPause() {
        if (player != null) player.pause();
        super.onPause();
    }

    @Override protected void onResume() {
        super.onResume();
        reportAccess(); // the owner may have changed it in Android's settings
    }

    private boolean granted(String p) {
        return checkSelfPermission(p) == PackageManager.PERMISSION_GRANTED;
    }

    private void reportAccess() {
        int sdk = Build.VERSION.SDK_INT;
        boolean images = sdk >= 33 && granted("android.permission.READ_MEDIA_IMAGES");
        boolean video = sdk >= 33 && granted("android.permission.READ_MEDIA_VIDEO");
        boolean selected = sdk >= 34 && granted("android.permission.READ_MEDIA_VISUAL_USER_SELECTED");
        boolean legacy = sdk < 33 && granted(Manifest.permission.READ_EXTERNAL_STORAGE);
        onAccess(sdk, images, video, selected, legacy);
    }

    /** Rust: ask for the permissions that let us see the library. */
    public void requestAccess() {
        runOnUiThread(() -> {
            ArrayList<String> ps = new ArrayList<>();
            int sdk = Build.VERSION.SDK_INT;
            if (sdk >= 33) {
                ps.add("android.permission.READ_MEDIA_IMAGES");
                ps.add("android.permission.READ_MEDIA_VIDEO");
            } else {
                ps.add(Manifest.permission.READ_EXTERNAL_STORAGE);
                if (sdk <= 29) ps.add(Manifest.permission.WRITE_EXTERNAL_STORAGE);
            }
            if (sdk >= 29) ps.add(Manifest.permission.ACCESS_MEDIA_LOCATION);
            requestPermissions(ps.toArray(new String[0]), ASK_ACCESS);
        });
    }

    /** Rust: Android won't ask again; open our page in its settings. */
    public void openAppSettings() {
        runOnUiThread(() -> startActivity(new Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                Uri.parse("package:" + getPackageName()))));
    }

    /** Rust: whether Android would still show the permission question. */
    public boolean canAskAccess() {
        String p = Build.VERSION.SDK_INT >= 33 ? "android.permission.READ_MEDIA_IMAGES"
                : Manifest.permission.READ_EXTERNAL_STORAGE;
        return shouldShowRequestPermissionRationale(p);
    }

    @Override public void onRequestPermissionsResult(int code, String[] perms, int[] results) {
        super.onRequestPermissionsResult(code, perms, results);
        onAsked();
        reportAccess();
        onLibraryChanged();
    }

    /** Rust (library thread): every photo and video, packed. */
    public byte[] queryLibrary(boolean trashed) { return Library.query(this, trashed); }

    /** Rust (thumbnail threads): one square thumbnail, or null. */
    public byte[] loadThumb(long id, boolean video, int orientation, int size) {
        return Thumbs.load(this, id, video, orientation, size);
    }

    /** Rust (viewer threads): a whole picture at screen size; see Pictures. */
    public byte[] decodePicture(long id, int orientation, int maxW, int maxH) {
        return Pictures.decode(this, id, orientation, maxW, maxH);
    }

    /** Rust (viewer threads): part of a picture at full detail. */
    public byte[] decodeRegion(long id, int orientation, int x, int y, int w, int h, int sample) {
        return Pictures.decodeRegion(this, id, orientation, x, y, w, h, sample);
    }

    /** Rust (viewer threads): a GIF's bytes. */
    public byte[] readAll(long id) { return Pictures.readAll(this, id); }

    /** Rust (INFO panel): camera, aperture, shutter, ISO, location, one per line. */
    public String pictureDetails(long id) { return String.join("\n", Pictures.details(this, id)); }

    private Player player() {
        if (player == null) player = new Player(this);
        return player;
    }

    /** Rust (drawing thread): the video player. See Player. */
    public void videoOpen(long id, int texName) { player().open(id, texName); }
    public void videoOpenVault(long handle, int texName) { player().openVault(handle, texName); }
    public float[] videoUpdate() { return player().update(); }
    public void videoPlay() { player().play(); }
    public void videoPause() { player().pause(); }
    public void videoSeek(int ms) { player().seek(ms); }
    public int videoPosition() { return player().position(); }
    public int videoDuration() { return player().duration(); }
    public boolean videoPlaying() { return player().playing(); }
    public void videoMute(boolean muted) { player().setMuted(muted); }
    public void videoClose() { player().close(); }

    /** Rust: share, Bin, favourites. See MediaActions. On Android 11+ the
     *  answer comes later through onActionDone. */
    public void share(long[] ids, boolean[] video) { MediaActions.share(this, ids, video); }
    public void mediaRequest(int kind, long[] ids, boolean[] video, boolean on) {
        MediaActions.request(this, kind, ids, video, on);
    }
    public boolean canHeic() { return Editing.canHeic(); }
    public boolean editConvert(long id, int orientation, int w, int h, int format, int quality, int fd, boolean keepDetails, boolean noLocation) {
        return Editing.convert(this, id, orientation, w, h, format, quality, fd, keepDetails, noLocation);
    }
    public void gifDone() { FrameReader.close(); }
    public boolean readerOpen(long id, long startUs) { return FrameReader.open(this, id, startUs); }
    public boolean readerAdvance(long us) { return FrameReader.advance(us); }
    public byte[] readerPlane(int i) { return FrameReader.plane(i); }
    public int[] readerInfo() { return FrameReader.info(); }
    public byte[] motionEnds(long id, int scan) { return Motion.ends(this, id, scan); }
    public boolean gifVideoStart(int fd, int w, int h, int fps, int bitRate) { return GifVideo.start(fd, w, h, fps, bitRate); }
    public boolean gifVideoPut(byte[] yuv, long ptsUs) { return GifVideo.put(yuv, ptsUs); }
    public String gifVideoFinish() { return GifVideo.finish(); }
    public void gifVideoAbort() { GifVideo.abort(); }
    public void clipStrip(long id, int count, int height, int gen) { Frames.strip(this, id, count, height, gen); }
    public void clipStripVault(long handle, int count, int height, int gen) { Frames.stripVault(handle, count, height, gen); }
    public long[] clipVideoInfoVault(long handle) { return Frames.videoInfoVault(handle); }
    public String clipRun(long id, long startUs, long endUs, boolean exact, boolean keepSound, int fd) {
        return Clipper.run(this, id, startUs, endUs, exact, keepSound, fd);
    }
    public String clipRunVault(long handle, long startUs, long endUs, boolean exact, boolean keepSound, int fd) {
        return Clipper.runVault(handle, startUs, endUs, exact, keepSound, fd);
    }
    public boolean moveOne(long id, boolean video, String rel, String name) { return MediaActions.moveOne(this, id, video, rel, name); }
    public String trashLegacy(long[] ids, boolean[] video) { return MediaActions.trashLegacy(this, ids, video); }
    public boolean restoreLegacy(String stored, String original) { return MediaActions.restoreLegacy(this, stored, original); }
    public String binDir() { return MediaActions.binDir(this).getAbsolutePath(); }
    public byte[] loadThumbPath(String path, boolean video, int size) { return Thumbs.load(this, 0, path, video, 0, size); }
    public boolean canManageMedia() { return MediaActions.canManageMedia(this); }

    // Saving copies (Saver.java); called from Rust worker threads.
    public String saverRelPath(long id, boolean video) { return Saver.relPath(this, id, video); }
    public boolean saverExists(String rel, String name) { return Saver.exists(this, rel, name); }
    public String saverBegin(String rel, String name, String mime, long takenMs, boolean video) {
        return Saver.begin(this, rel, name, mime, takenMs, video);
    }
    public int saverOpenFd(String uri, String mode) { return Saver.openFd(this, uri, mode); }
    public boolean saverFinish(String uri, long takenMs) { return Saver.finish(this, uri, takenMs); }
    public void saverAbandon(String uri) { Saver.abandon(this, uri); }

    // Editing pictures (Editing.java); called from Rust worker threads.
    public android.graphics.Bitmap editRegion(long id, int x, int y, int w, int h) { return Editing.region(this, id, x, y, w, h); }
    public android.graphics.Bitmap editWhole(long id) { return Editing.whole(this, id); }
    public android.graphics.Bitmap editWholeBytes(byte[] rawBytes) { return Editing.wholeBytes(rawBytes); }
    public byte[] editEncodeBitmap(android.graphics.Bitmap b, int format, int quality) { return Editing.encodeBitmap(b, format, quality); }
    public android.graphics.Bitmap editBlank(int w, int h) { return Editing.blank(w, h); }
    public boolean editWrite(long srcId, android.graphics.Bitmap b, int format, int quality, int fd, boolean keepDetails, boolean noLocation) {
        return Editing.write(this, srcId, b, format, quality, fd, keepDetails, noLocation);
    }
    public boolean editLossless(long id, int fd, int orientation) { return Editing.losslessRotate(this, id, fd, orientation); }
    public int sdk() { return Build.VERSION.SDK_INT; }

    @Override protected void onActivityResult(int request, int result, Intent data) {
        super.onActivityResult(request, result, data);
        if (request > 100 && request <= 105) onActionDone(request - 100, result == RESULT_OK);
    }

    /** Search: show or hide the keyboard. Called from Rust's thread. */
    public void showKeyboard(boolean show) {
        runOnUiThread(() -> {
            InputMethodManager imm = (InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
            if (show) { input.requestFocus(); imm.showSoftInput(input, 0); }
            else {
                imm.hideSoftInputFromWindow(input.getWindowToken(), 0);
                input.clearFocus();
            }
        });
    }

    /** Search / Vault: replace text and tell the keyboard to start over. */
    public void setText(String initial) {
        runOnUiThread(() -> {
            BaseInputConnection.removeComposingSpans(text);
            text.replace(0, text.length(), initial == null ? "" : initial);
            Selection.setSelection(text, text.length());
            ((InputMethodManager) getSystemService(INPUT_METHOD_SERVICE)).restartInput(input);
            onText(text.toString(), text.length(), text.length(), -1, -1);
        });
    }

    /** Search: empty the text, and tell the keyboard to start over. */
    public void clearText() { setText(""); }

    // --- Shared Private Vault (.HoloVault): Storage, RAM Decode, FLAG_SECURE & Hardware TEE BiometricPrompt ---

    public boolean hasAllFilesAccess() {
        if (Build.VERSION.SDK_INT >= 30) {
            return Environment.isExternalStorageManager();
        }
        return granted(Manifest.permission.WRITE_EXTERNAL_STORAGE);
    }

    public void requestAllFilesAccess() {
        runOnUiThread(() -> {
            if (Build.VERSION.SDK_INT >= 30) {
                try {
                    startActivity(new Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
                            Uri.parse("package:" + getPackageName())));
                } catch (Exception e) {
                    try {
                        startActivity(new Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION));
                    } catch (Exception ignored) {}
                }
            } else {
                requestPermissions(new String[] {
                        Manifest.permission.READ_EXTERNAL_STORAGE,
                        Manifest.permission.WRITE_EXTERNAL_STORAGE
                }, ASK_ACCESS);
            }
        });
    }

    public void setSecureScreen(boolean secure) {
        runOnUiThread(() -> {
            if (secure) {
                getWindow().addFlags(WindowManager.LayoutParams.FLAG_SECURE);
            } else {
                getWindow().clearFlags(WindowManager.LayoutParams.FLAG_SECURE);
            }
        });
    }

    public boolean isBiometricPromptActive() {
        return biometricPromptActive;
    }

    public byte[] decodeVaultImage(byte[] rawBytes, int maxW, int maxH) {
        return Pictures.decodeBytes(rawBytes, maxW, maxH);
    }

    public byte[] decodeVaultThumb(byte[] rawBytes, int size) {
        return Pictures.decodeThumbBytes(rawBytes, size);
    }

    public byte[] videoThumbVault(long handle, int size) {
        return Pictures.videoThumbVault(handle, size);
    }

    public String mediaPath(long id, boolean video) {
        return MediaActions.mediaPath(this, id, video);
    }

    public boolean deletePathAndScan(long id, boolean video, String path) {
        return MediaActions.deletePathAndScan(this, id, video, path);
    }

    public void scanFile(String path) {
        MediaActions.scanFile(this, path);
    }

    public boolean canUseBiometrics() {
        if (Build.VERSION.SDK_INT < 28) return false;
        if (Build.VERSION.SDK_INT >= 30) {
            BiometricManager bm = getSystemService(BiometricManager.class);
            return bm != null && bm.canAuthenticate(BiometricManager.Authenticators.BIOMETRIC_STRONG)
                    == BiometricManager.BIOMETRIC_SUCCESS;
        }
        return getPackageManager().hasSystemFeature(PackageManager.FEATURE_FINGERPRINT);
    }

    public boolean hasVaultBiometric() {
        return canUseBiometrics() && new File(getFilesDir(), VAULT_BIO_FILE).isFile();
    }

    public void clearVaultBiometric() {
        File f = new File(getFilesDir(), VAULT_BIO_FILE);
        if (f.exists()) f.delete();
        try {
            KeyStore ks = KeyStore.getInstance("AndroidKeyStore");
            ks.load(null);
            if (ks.containsAlias(VAULT_BIO_ALIAS)) ks.deleteEntry(VAULT_BIO_ALIAS);
        } catch (Exception ignored) {}
    }

    private SecretKey getOrCreateBioKey(boolean recreate) throws Exception {
        KeyStore ks = KeyStore.getInstance("AndroidKeyStore");
        ks.load(null);
        if (recreate && ks.containsAlias(VAULT_BIO_ALIAS)) {
            ks.deleteEntry(VAULT_BIO_ALIAS);
        }
        if (ks.containsAlias(VAULT_BIO_ALIAS)) {
            return (SecretKey) ks.getKey(VAULT_BIO_ALIAS, null);
        }
        KeyGenerator kg = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore");
        KeyGenParameterSpec.Builder spec = new KeyGenParameterSpec.Builder(
                VAULT_BIO_ALIAS,
                KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .setUserAuthenticationRequired(true)
                .setInvalidatedByBiometricEnrollment(true);
        if (Build.VERSION.SDK_INT >= 30) {
            spec.setUserAuthenticationParameters(0, KeyProperties.AUTH_BIOMETRIC_STRONG);
        }
        kg.init(spec.build());
        return kg.generateKey();
    }

    public void enrollVaultBiometric(byte[] masterKey32) {
        if (Build.VERSION.SDK_INT < 28 || masterKey32 == null || masterKey32.length != 32 || !canUseBiometrics()) {
            onVaultBioResult(0, null, "Biometrics unavailable");
            return;
        }
        final byte[] keyCopy = Arrays.copyOf(masterKey32, 32);
        runOnUiThread(() -> {
            try {
                SecretKey sk = getOrCreateBioKey(true);
                Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
                cipher.init(Cipher.ENCRYPT_MODE, sk);

                BiometricPrompt prompt = new BiometricPrompt.Builder(this)
                        .setTitle("Enable Fingerprint Unlock")
                        .setSubtitle("Lock your Private Vault key in hardware TEE")
                        .setNegativeButton("Skip", getMainExecutor(), (d, w) -> {
                            Arrays.fill(keyCopy, (byte) 0);
                            biometricPromptActive = false;
                            onVaultBioResult(0, null, "");
                        })
                        .build();
                biometricPromptActive = true;
                prompt.authenticate(new BiometricPrompt.CryptoObject(cipher), new CancellationSignal(),
                        getMainExecutor(), new BiometricPrompt.AuthenticationCallback() {
                            @Override
                            public void onAuthenticationSucceeded(BiometricPrompt.AuthenticationResult res) {
                                biometricPromptActive = false;
                                try {
                                    Cipher c = res.getCryptoObject().getCipher();
                                    byte[] iv = c.getIV();
                                    byte[] ct = c.doFinal(keyCopy);
                                    File tmp = new File(getFilesDir(), VAULT_BIO_FILE + ".tmp");
                                    File dst = new File(getFilesDir(), VAULT_BIO_FILE);
                                    try (FileOutputStream fos = new FileOutputStream(tmp)) {
                                        fos.write(iv.length);
                                        fos.write(iv);
                                        fos.write(ct);
                                    }
                                    tmp.renameTo(dst);
                                    onVaultBioResult(1, null, "");
                                } catch (Exception e) {
                                    onVaultBioResult(0, null, "Fingerprint setup failed");
                                } finally {
                                    Arrays.fill(keyCopy, (byte) 0);
                                }
                            }
                            @Override
                            public void onAuthenticationError(int code, CharSequence err) {
                                biometricPromptActive = false;
                                Arrays.fill(keyCopy, (byte) 0);
                                onVaultBioResult(0, null, err != null ? err.toString() : "");
                            }
                        });
            } catch (Exception e) {
                biometricPromptActive = false;
                Arrays.fill(keyCopy, (byte) 0);
                onVaultBioResult(0, null, "Fingerprint setup unavailable");
            }
        });
    }

    public void unlockVaultBiometric() {
        if (Build.VERSION.SDK_INT < 28 || !hasVaultBiometric()) {
            onVaultBioResult(3, null, "");
            return;
        }
        runOnUiThread(() -> {
            try {
                File f = new File(getFilesDir(), VAULT_BIO_FILE);
                byte[] all;
                try (FileInputStream fis = new FileInputStream(f)) {
                    all = fis.readAllBytes();
                }
                if (all.length < 1 + 12 + 32 + 16) {
                    clearVaultBiometric();
                    onVaultBioResult(3, null, "");
                    return;
                }
                int ivLen = all[0] & 0xFF;
                byte[] iv = Arrays.copyOfRange(all, 1, 1 + ivLen);
                byte[] ct = Arrays.copyOfRange(all, 1 + ivLen, all.length);

                KeyStore ks = KeyStore.getInstance("AndroidKeyStore");
                ks.load(null);
                SecretKey sk = (SecretKey) ks.getKey(VAULT_BIO_ALIAS, null);
                if (sk == null) {
                    clearVaultBiometric();
                    onVaultBioResult(3, null, "");
                    return;
                }
                Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
                cipher.init(Cipher.DECRYPT_MODE, sk, new GCMParameterSpec(128, iv));

                BiometricPrompt prompt = new BiometricPrompt.Builder(this)
                        .setTitle("Unlock Private Vault")
                        .setSubtitle("Scan your fingerprint to view private media")
                        .setNegativeButton("Use Password", getMainExecutor(), (d, w) -> {
                            biometricPromptActive = false;
                            onVaultBioResult(3, null, "");
                        })
                        .build();
                biometricPromptActive = true;
                prompt.authenticate(new BiometricPrompt.CryptoObject(cipher), new CancellationSignal(),
                        getMainExecutor(), new BiometricPrompt.AuthenticationCallback() {
                            @Override
                            public void onAuthenticationSucceeded(BiometricPrompt.AuthenticationResult res) {
                                biometricPromptActive = false;
                                byte[] raw = null;
                                try {
                                    raw = res.getCryptoObject().getCipher().doFinal(ct);
                                    onVaultBioResult(2, raw, "");
                                } catch (Exception e) {
                                    onVaultBioResult(3, null, "Unlock with vault password");
                                } finally {
                                    if (raw != null) Arrays.fill(raw, (byte) 0);
                                }
                            }
                            @Override
                            public void onAuthenticationError(int code, CharSequence err) {
                                biometricPromptActive = false;
                                if (code == BiometricPrompt.BIOMETRIC_ERROR_USER_CANCELED
                                        || code == BiometricPrompt.BIOMETRIC_ERROR_CANCELED) {
                                    onVaultBioResult(0, null, "");
                                } else {
                                    onVaultBioResult(3, null, err != null ? err.toString() : "");
                                }
                            }
                        });
            } catch (KeyPermanentlyInvalidatedException e) {
                biometricPromptActive = false;
                clearVaultBiometric();
                onVaultBioResult(3, null, "Biometrics changed — enter vault password");
            } catch (Exception e) {
                biometricPromptActive = false;
                onVaultBioResult(3, null, "");
            }
        });
    }

    static native void onVaultBioResult(int kind, byte[] key32, String msg);
    static native long vaultStreamSize(long handle);
    static native int vaultStreamReadAt(long handle, long pos, byte[] buf, int offset, int size);
    static native long vaultStreamClone(long handle);
    static native void vaultStreamClose(long handle);

    static native void onText(String text, int selStart, int selEnd, int compStart, int compEnd);
    static native void onSearchAction();
    static native void onKeyboard(int bottom);

    /** Hands the keyboard's edits to Rust as the whole text each time. */
    private static final class Bridge extends BaseInputConnection {
        private final Editable text;
        Bridge(View v, Editable text) { super(v, true); this.text = text; }
        @Override public Editable getEditable() { return text; }
        private boolean push(boolean r) {
            Editable e = getEditable();
            onText(e.toString(), Selection.getSelectionStart(e), Selection.getSelectionEnd(e),
                    getComposingSpanStart(e), getComposingSpanEnd(e));
            return r;
        }
        @Override public boolean commitText(CharSequence t, int p) { return push(super.commitText(t, p)); }
        @Override public boolean setComposingText(CharSequence t, int p) { return push(super.setComposingText(t, p)); }
        @Override public boolean finishComposingText() { return push(super.finishComposingText()); }
        @Override public boolean deleteSurroundingText(int b, int a) { return push(super.deleteSurroundingText(b, a)); }
        @Override public boolean setSelection(int s, int e) { return push(super.setSelection(s, e)); }
        @Override public boolean setComposingRegion(int s, int e) { return push(super.setComposingRegion(s, e)); }
        @Override public boolean deleteSurroundingTextInCodePoints(int b, int a) {
            return push(super.deleteSurroundingTextInCodePoints(b, a));
        }
        @Override public boolean endBatchEdit() { boolean more = super.endBatchEdit(); push(true); return more; }
        @Override public boolean performEditorAction(int action) { onSearchAction(); return true; }
        /** Some keyboards send keys instead of text: Backspace, Enter, plain letters. */
        @Override public boolean sendKeyEvent(KeyEvent k) {
            if (k.getAction() != KeyEvent.ACTION_DOWN) return true;
            Editable e = getEditable();
            int s = Selection.getSelectionStart(e), end = Selection.getSelectionEnd(e);
            switch (k.getKeyCode()) {
                case KeyEvent.KEYCODE_DEL:
                    if (s != end) { e.delete(Math.min(s, end), Math.max(s, end)); return push(true); }
                    return push(super.deleteSurroundingTextInCodePoints(1, 0));
                case KeyEvent.KEYCODE_ENTER: onSearchAction(); return true;
                default:
                    int u = k.getUnicodeChar();
                    return u == 0 || commitText(new String(Character.toChars(u)), 1);
            }
        }
    }

    static native void onActionDone(int kind, boolean ok);
    static native void onBack();
    static native void onOpen(String uri, String mime, String name, long size, long modifiedMs);
    static native void onVideoFrame();
    static native void onStripFrame(int gen, int index, int w, int h, int[] argb);
    static native void onClipProgress(int percent);
    static native void onVideoState(int state, int w, int h);
    static native void onInsets(int top, int bottom, int left, int right);
    static native void onAccess(int sdk, boolean images, boolean video, boolean selected, boolean legacy);
    static native void onAsked();
    static native void onLibraryChanged();
}
