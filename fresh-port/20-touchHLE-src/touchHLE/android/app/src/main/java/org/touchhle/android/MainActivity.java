/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 *
 * Parts of this file are derived from SDL 2's Android project template, which
 * has a different license. Please see vendor/SDL/LICENSE.txt for details.
 */
package org.touchhle.android;

import android.Manifest;
import android.annotation.TargetApi;
import android.app.ActivityManager;
import android.app.AlarmManager;
import android.app.ApplicationExitInfo;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.ContentResolver;
import android.content.ContentValues;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.os.Build;
import android.content.ComponentCallbacks2;
import android.content.pm.ActivityInfo;
import android.content.pm.PackageManager;
import android.hardware.Sensor;
import android.hardware.display.DisplayManager;
import android.media.AudioManager;
import android.media.MediaScannerConnection;
import android.net.Uri;
import android.os.Bundle;
import android.os.Environment;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.provider.MediaStore;
import android.util.Log;
import android.view.WindowInsets;
import android.view.WindowManager;
import android.view.inputmethod.InputMethodManager;

import java.io.BufferedReader;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.Date;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

import org.libsdl.app.SDLActivity;
import org.libsdl.app.SDLSurface;

/**
 * A wrapper class over SDLActivity
 */

public class MainActivity extends SDLActivity {
    // SDL 默认用加速度计轮询屏幕旋转，即使在村庄也会持续采样。
    // 游戏体感直接读原生传感器，这里只需要知道显示方向有没有变。
    @Override
    protected SDLSurface createSDLSurface(Context context) {
        return new GameSurface(context);
    }

    private static final class GameSurface extends SDLSurface implements DisplayManager.DisplayListener {
        private final DisplayManager displays;
        private boolean listening;

        GameSurface(Context context) {
            super(context);
            displays = (DisplayManager) context.getSystemService(Context.DISPLAY_SERVICE);
        }

        @Override
        public void enableSensor(int type, boolean enabled) {
            if (type != Sensor.TYPE_ACCELEROMETER || displays == null) {
                super.enableSensor(type, enabled);
                return;
            }
            // 首次启动时 SDL 会在启动线程和恢复画面时各调用一次。
            if (enabled == listening) return;
            listening = enabled;
            if (enabled) {
                displays.registerDisplayListener(this, new Handler(Looper.getMainLooper()));
                updateOrientation();
            } else {
                displays.unregisterDisplayListener(this);
            }
        }

        private void updateOrientation() {
            // 和 SDLActivity 启动时一致，按窗口当前的显示方向判断，遵守系统方向锁。
            int orientation = SDLActivity.getCurrentOrientation();
            if (orientation != mCurrentOrientation) {
                mCurrentOrientation = orientation;
                SDLActivity.onNativeOrientationChanged(orientation);
                Log.v("touchHLE", "[方向] 显示旋转已更新 " + orientation);
            }
        }

        @Override public void onDisplayAdded(int id) {}
        @Override public void onDisplayRemoved(int id) {}
        @Override public void onDisplayChanged(int id) {
            if (listening) updateOrientation();
        }
    }

    @Override
    protected String[] getLibraries() {
        return new String[]{
            "SDL2",
            "touchHLE"
        };
    }

    /**
     * [2026-10-06 第九轮 R9-B7] 两个横屏方向都放开时(window.rs 的 set_sdl2_orientation 在安卓横屏下给
     * "LandscapeLeft LandscapeRight"),SDL 会选 SCREEN_ORIENTATION_SENSOR_LANDSCAPE,它无视系统的「方向锁定」。
     * 原版 iPad 会遵守方向锁,这里改用 USER_LANDSCAPE(两个横屏随传感器翻转,但遵守方向锁)。其余情形交给 SDL。
     */
    @Override
    public void setOrientationBis(int w, int h, boolean resizable, String hint) {
        if (hint != null && hint.contains("LandscapeLeft") && hint.contains("LandscapeRight")
                && !hint.contains("Portrait")) {
            Log.v("touchHLE", "setOrientation() 两个横屏都允许 → USER_LANDSCAPE(遵守系统方向锁) hint=" + hint);
            setRequestedOrientation(ActivityInfo.SCREEN_ORIENTATION_USER_LANDSCAPE);
            return;
        }
        super.setOrientationBis(w, h, resizable, hint);
    }

    /** 上次转发前台内存告警的时刻(elapsedRealtime 毫秒)。 */
    private long mLastTrimForwardMs = -1;

    /**
     * [2026-10-29 第十一轮 R11-H-5] SDL 只接了 onLowMemory,它约等于后台档位,前台几乎收不到。前台内存吃紧时系统先回调
     * onTrimMemory(TRIM_MEMORY_RUNNING_LOW / RUNNING_CRITICAL),这里转给 nativeLowMemory,复用现成的 SDL_APP_LOWMEMORY →
     * applicationDidReceiveMemoryWarning:(原版只做 [[CCDirector sharedDirector] purgeCachedData])链路。
     * 后台档位不转(挂起期间宿主本来就不处理);30 秒内只转一次,原版 iOS 告警也不会接连来。
     * Android 14 起这两个档位被标为弃用、系统不再保证投递,只是补全来源,不能当成防被杀的手段。
     */
    @Override
    public void onTrimMemory(int level) {
        super.onTrimMemory(level);
        if (mBrokenLibraries) {
            return;
        }
        if (level != ComponentCallbacks2.TRIM_MEMORY_RUNNING_LOW
                && level != ComponentCallbacks2.TRIM_MEMORY_RUNNING_CRITICAL) {
            return;
        }
        long now = SystemClock.elapsedRealtime();
        if (mLastTrimForwardMs >= 0 && now - mLastTrimForwardMs < 30_000) {
            return;
        }
        mLastTrimForwardMs = now;
        Log.v("touchHLE", "onTrimMemory(" + level + ") 前台内存吃紧 → 转发内存告警");
        nativeLowMemory();
    }

    /** 与 window.rs 的 reset_text_input_connection 一致。 */
    private static final int COMMAND_RESTART_INPUT = COMMAND_USER + 1;
    /** 与 mole_host.rs 的 set_audio_category 一致:参数 1 = 与别的 App 混音,0 = 独占。 */
    private static final int COMMAND_AUDIO_CATEGORY = COMMAND_USER + 2;

    /**
     * [2026-10-29 第十八轮 R18-C-1] 告诉宿主有没有别的 App 在放音乐(原版 kAudioSessionProperty_OtherAudioIsPlaying)。
     * 原版 CocosDenshion 据此选 Ambient(混音、不放背景音乐,只出音效)或 SoloAmbient(独占、放背景音乐)。
     */
    private static native void nativeSetOtherAudioPlaying(boolean playing);

    /** 上次游戏选的是不是独占类别(-1 = 还没选)。 */
    private int mAudioSolo = -1;
    private final AudioManager.OnAudioFocusChangeListener mAudioFocusListener = focusChange -> { };

    private final Handler mAudioRecheck = new Handler(Looper.getMainLooper());

    private void reportOtherAudio() {
        mAudioRecheck.removeCallbacksAndMessages(null);
        if (mBrokenLibraries) {
            return;
        }
        AudioManager am = (AudioManager) getSystemService(Context.AUDIO_SERVICE);
        boolean playing = am != null && am.isMusicActive();
        try {
            nativeSetOtherAudioPlaying(playing);
        } catch (UnsatisfiedLinkError e) {
            Log.w("touchHLE", "nativeSetOtherAudioPlaying 不可用", e);
            return;
        }
        // 回前台时别的音乐已经停了、游戏上次选的是独占:像 iOS 重新激活 SoloAmbient 会话一样重新拿回音频焦点。
        if (!playing && mAudioSolo == 1 && am != null) {
            am.requestAudioFocus(mAudioFocusListener, AudioManager.STREAM_MUSIC, AudioManager.AUDIOFOCUS_GAIN);
        }
    }

    /**
     * [2026-12-24 第二十轮] 刚离开的那个 App 往往在我们 onResume 之后零点几秒才真正停下声音,所以还在响就再查几次。
     * 宿主恢复自己的声音之前会等这个结果(mole_host.rs 的 settle_other_audio),之后它不再采信「在响」。
     */
    private void reportOtherAudioOnResume() {
        reportOtherAudio();
        for (int delay = 150; delay <= 450; delay += 150) {
            mAudioRecheck.postDelayed(this::recheckOtherAudio, delay);
        }
    }

    private void recheckOtherAudio() {
        AudioManager am = (AudioManager) getSystemService(Context.AUDIO_SERVICE);
        if (!mBrokenLibraries && am != null && !am.isMusicActive()) {
            reportOtherAudio();
        }
    }

    private static boolean sLastExitNoted = false;
    /** 下标是 ApplicationExitInfo 的原因号 */
    private static final String[] EXIT_REASONS = {"不明", "自己退出", "被信号结束", "内存不足", "Java 崩溃", "原生崩溃", "无响应",
            "初始化失败", "权限变更", "占资源过多", "玩家划掉或强行停止", "系统用户停用", "依赖的进程没了", "其他"};

    /**
     * [2026-12-24 第二十轮] 安卓 11 起:把上一次进程是怎么没的补写到那一次的日志末尾。闪退、被系统回收、无响应时宿主来不及写,
     * 日志停在半路,看不出原因(群里因此误判过)。必须在加载原生库之前调:宿主一开新日志,上一次的就改名成 touchHLE_log.prev.txt。
     */
    private void noteLastExit() {
        if (sLastExitNoted || Build.VERSION.SDK_INT < Build.VERSION_CODES.R) {
            return;
        }
        sLastExitNoted = true;
        try {
            File log = new File(getExternalFilesDir(null), "touchHLE_log.txt");
            long lastWrite = log.lastModified();
            if (lastWrite == 0) {
                return;
            }
            StringBuilder sb = new StringBuilder();
            for (ApplicationExitInfo e : getSystemService(ActivityManager.class)
                    .getHistoricalProcessExitReasons(null, 0, 5)) {
                if (e.getTimestamp() >= lastWrite - 2000) {
                    int reason = e.getReason();
                    sb.insert(0, "[上次退出] " + new Date(e.getTimestamp()) + " 原因=" + reason + " "
                            + (reason < EXIT_REASONS.length ? EXIT_REASONS[reason] : "其他")
                            + " 状态=" + e.getStatus() + " 说明=" + e.getDescription()
                            + " 占内存=" + e.getPss() / 1024 + "MB\n");
                }
            }
            if (sb.length() > 0) {
                try (OutputStream out = new FileOutputStream(log, true)) {
                    out.write(sb.toString().getBytes(StandardCharsets.UTF_8));
                }
            }
        } catch (Exception e) {
            Log.w("touchHLE", "上次退出原因没写成", e);
        }
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        noteLastExit();
        super.onCreate(savedInstanceState);
        extendIntoCutout();
        stayBelowCaption();
        reportOtherAudio();
        // targetSdk 31 的应用在安卓 13+ 上,系统会在建第一个通知渠道时弹「是否允许通知」(应用在前台时)。
        ensureNotificationChannel(this);
    }

    /**
     * [2026-12-24 第二十轮] 刘海屏、挖孔屏横着拿时,画面伸进刘海那一侧铺满整块屏幕。默认模式下全屏窗口会让开刘海:那一侧多一条
     * 黑边,逻辑屏又是按整块物理屏的比例算的,画面被横向压扁约 4%(玩家日志:画布比物理屏窄 3.8%)。
     */
    private void extendIntoCutout() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.P) {
            return;
        }
        WindowManager.LayoutParams lp = getWindow().getAttributes();
        // 短边模式伸不进长边的挖孔(三折叠展开、折叠内屏、带刘海的大平板横着拿时);安卓 11 起可以伸进任意一边。
        lp.layoutInDisplayCutoutMode = Build.VERSION.SDK_INT >= Build.VERSION_CODES.R
                ? WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS
                : WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES;
        getWindow().setAttributes(lp);
    }

    /**
     * [2026-12-25] 平板的自由小窗、桌面模式:系统画的标题栏压在窗口最上面,全屏画面会伸到它底下,头像和金币只剩半截。
     * 安卓 15 从小窗切回全屏后仍可能报告旧标题栏高度。只在多窗口模式下让位。
     */
    private void stayBelowCaption() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R || mLayout == null) {
            return;
        }
        mLayout.setOnApplyWindowInsetsListener((v, insets) -> {
            int top = isInMultiWindowMode() ? insets.getInsets(WindowInsets.Type.captionBar()).top : 0;
            v.setPadding(0, top, 0, 0);
            return v.onApplyWindowInsets(insets);
        });
    }

    // ───── [2026-12-24 第二十轮] 拍照进系统相册 ─────
    // 宿主(ui_image.rs 的 save_image_to_host_album)把照片写进 <getExternalFilesDir>/screenshots,再发 COMMAND_PHOTO_SAVED。
    // 那是应用专属目录,相册不收录,卸载还会一起删掉;这里把照片搬进系统相册的「摩尔庄园HD」,以前拍的也一并搬。
    // 搬成功才删原文件,没搬成的留着,下次拍照再试。
    private static final int COMMAND_PHOTO_SAVED = COMMAND_USER + 5;
    private static final int REQUEST_SAVE_PHOTO = 0x5501;
    private static final String PHOTO_ALBUM = "摩尔庄园HD";
    private final ExecutorService mPhotoExecutor = Executors.newSingleThreadExecutor();

    private void publishPhotos() {
        // 安卓 10 起写自己的照片不需要权限;安卓 6~9 要运行时授权;更早的装机时就给了。
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M && Build.VERSION.SDK_INT < Build.VERSION_CODES.Q
                && checkSelfPermission(Manifest.permission.WRITE_EXTERNAL_STORAGE) != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(new String[]{Manifest.permission.WRITE_EXTERNAL_STORAGE}, REQUEST_SAVE_PHOTO);
            return;
        }
        mPhotoExecutor.execute(this::movePhotosToGallery);
    }

    @Override
    public void onRequestPermissionsResult(int requestCode, String[] permissions, int[] grantResults) {
        if (requestCode == REQUEST_SAVE_PHOTO) {
            if (grantResults.length > 0 && grantResults[0] == PackageManager.PERMISSION_GRANTED) {
                publishPhotos();
            }
            return;
        }
        super.onRequestPermissionsResult(requestCode, permissions, grantResults);
    }

    private void movePhotosToGallery() {
        File base = getExternalFilesDir(null);
        File[] photos = base == null ? null : new File(base, "screenshots")
                .listFiles((d, name) -> !name.startsWith(".") && name.endsWith(".png"));
        if (photos == null) {
            return;
        }
        Arrays.sort(photos);
        for (File photo : photos) {
            try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    insertPhoto(photo);
                } else {
                    copyPhotoToPictures(photo);
                }
                //noinspection ResultOfMethodCallIgnored
                photo.delete();
            } catch (Exception e) {
                Log.w("touchHLE", "照片没能存进相册 " + photo, e);
            }
        }
    }

    @TargetApi(Build.VERSION_CODES.Q)
    private void insertPhoto(File photo) throws IOException {
        ContentResolver resolver = getContentResolver();
        ContentValues values = new ContentValues();
        values.put(MediaStore.Images.Media.DISPLAY_NAME, photo.getName());
        values.put(MediaStore.Images.Media.MIME_TYPE, "image/png");
        values.put(MediaStore.Images.Media.RELATIVE_PATH, Environment.DIRECTORY_PICTURES + "/" + PHOTO_ALBUM);
        values.put(MediaStore.Images.Media.DATE_TAKEN, photo.lastModified());
        values.put(MediaStore.Images.Media.IS_PENDING, 1);
        Uri uri = resolver.insert(MediaStore.Images.Media.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY), values);
        if (uri == null) {
            throw new IOException("系统相册没有接受新照片");
        }
        try {
            try (InputStream in = new FileInputStream(photo); OutputStream out = resolver.openOutputStream(uri)) {
                if (out == null) {
                    throw new IOException("打不开相册文件 " + uri);
                }
                copyStream(in, out);
            }
            values.clear();
            values.put(MediaStore.Images.Media.IS_PENDING, 0);
            resolver.update(uri, values, null, null);
        } catch (Exception e) {
            resolver.delete(uri, null, null);
            throw e;
        }
    }

    @SuppressWarnings("deprecation")
    private void copyPhotoToPictures(File photo) throws IOException {
        File dir = new File(Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_PICTURES), PHOTO_ALBUM);
        if (!dir.isDirectory() && !dir.mkdirs()) {
            throw new IOException("建不了相册目录 " + dir);
        }
        File target = new File(dir, photo.getName());
        try (InputStream in = new FileInputStream(photo); OutputStream out = new FileOutputStream(target)) {
            copyStream(in, out);
        } catch (IOException e) {
            //noinspection ResultOfMethodCallIgnored
            target.delete();
            throw e;
        }
        MediaScannerConnection.scanFile(this, new String[]{target.getPath()}, new String[]{"image/png"}, null);
    }

    private static void copyStream(InputStream in, OutputStream out) throws IOException {
        byte[] buffer = new byte[64 * 1024];
        for (int n; (n = in.read(buffer)) > 0; ) {
            out.write(buffer, 0, n);
        }
    }

    // ───── [2026-10-29 第十八轮 R18-C-2] 本地提醒 ─────
    // 原版切后台时预约「作物成熟 / 作物快枯萎 / 摩尔派遣回来 / 太久没来」,回前台时全部取消。宿主(mole_host.rs)把每条
    // 写成 <getExternalFilesDir>/mole_notify/<触发毫秒>-<序号>.txt(第 1 行触发时刻毫秒时间戳,第 2 行正文,第 3 行按钮文字),
    // 再发 COMMAND_NOTIFY_SCHEDULE;这里读走、用 AlarmManager 排上并删除文件。不精确闹钟即可(安卓 12+ 精确闹钟要额外权限)。
    // 重启手机后已排的提醒会丢,与原版无关紧要的差别。
    static final String NOTIFY_CHANNEL = "moleworld_reminders";
    private static final int COMMAND_NOTIFY_SCHEDULE = COMMAND_USER + 3;
    private static final int COMMAND_NOTIFY_CANCEL = COMMAND_USER + 4;
    private static final String NOTIFY_PREFS = "moleworld_notify";
    private static final String NOTIFY_NEXT_ID = "next_id";

    static void ensureNotificationChannel(Context context) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) {
            return;
        }
        NotificationManager nm = (NotificationManager) context.getSystemService(Context.NOTIFICATION_SERVICE);
        if (nm == null || nm.getNotificationChannel(NOTIFY_CHANNEL) != null) {
            return;
        }
        NotificationChannel channel = new NotificationChannel(NOTIFY_CHANNEL, "庄园提醒",
                NotificationManager.IMPORTANCE_DEFAULT);
        channel.setDescription("作物成熟、作物快枯萎、摩尔派遣回来等提醒");
        nm.createNotificationChannel(channel);
    }

    private File notifyDir() {
        File base = getExternalFilesDir(null);
        return base == null ? null : new File(base, "mole_notify");
    }

    private PendingIntent reminderIntent(int id, String body, int flags) {
        Intent intent = new Intent(this, NotificationReceiver.class)
                .putExtra(NotificationReceiver.EXTRA_ID, id);
        if (body != null) {
            intent.putExtra(NotificationReceiver.EXTRA_BODY, body);
        }
        return PendingIntent.getBroadcast(this, id, intent, PendingIntent.FLAG_IMMUTABLE | flags);
    }

    private void schedulePendingReminders() {
        File dir = notifyDir();
        File[] files = dir == null ? null : dir.listFiles((d, name) -> name.endsWith(".txt"));
        AlarmManager am = (AlarmManager) getSystemService(Context.ALARM_SERVICE);
        if (files == null || am == null) {
            return;
        }
        SharedPreferences prefs = getSharedPreferences(NOTIFY_PREFS, MODE_PRIVATE);
        int nextId = prefs.getInt(NOTIFY_NEXT_ID, 0);
        for (File f : files) {
            try (BufferedReader r = new BufferedReader(
                    new InputStreamReader(new FileInputStream(f), StandardCharsets.UTF_8))) {
                long fireMs = Long.parseLong(r.readLine().trim());
                String body = r.readLine();
                if (body != null && !body.isEmpty()) {
                    int id = nextId++;
                    am.set(AlarmManager.RTC_WAKEUP, fireMs,
                            reminderIntent(id, body, PendingIntent.FLAG_UPDATE_CURRENT));
                    Log.v("touchHLE", "本地提醒已排:" + body + " @" + fireMs);
                }
            } catch (Exception e) {
                Log.w("touchHLE", "读本地提醒预约失败 " + f, e);
            }
            //noinspection ResultOfMethodCallIgnored
            f.delete();
        }
        prefs.edit().putInt(NOTIFY_NEXT_ID, nextId).apply();
    }

    private void cancelAllReminders() {
        AlarmManager am = (AlarmManager) getSystemService(Context.ALARM_SERVICE);
        SharedPreferences prefs = getSharedPreferences(NOTIFY_PREFS, MODE_PRIVATE);
        int nextId = prefs.getInt(NOTIFY_NEXT_ID, 0);
        for (int id = 0; id < nextId; id++) {
            PendingIntent pi = reminderIntent(id, null, PendingIntent.FLAG_NO_CREATE);
            if (pi != null) {
                if (am != null) {
                    am.cancel(pi);
                }
                pi.cancel();
            }
        }
        prefs.edit().putInt(NOTIFY_NEXT_ID, 0).apply();
        NotificationManager nm = (NotificationManager) getSystemService(Context.NOTIFICATION_SERVICE);
        if (nm != null) {
            nm.cancelAll();
        }
    }

    @Override
    protected void onResume() {
        super.onResume();
        reportOtherAudioOnResume();
    }

    /** UI 线程:独占 = 申请 AUDIOFOCUS_GAIN(别的 App 暂停,同 iOS SoloAmbient 打断别的音频);混音 = 放掉焦点(两边一起响,同 Ambient)。 */
    private void applyAudioCategory(boolean mix) {
        mAudioSolo = mix ? 0 : 1;
        AudioManager am = (AudioManager) getSystemService(Context.AUDIO_SERVICE);
        if (am == null) {
            return;
        }
        if (mix) {
            am.abandonAudioFocus(mAudioFocusListener);
        } else {
            am.requestAudioFocus(mAudioFocusListener, AudioManager.STREAM_MUSIC, AudioManager.AUDIOFOCUS_GAIN);
        }
        Log.v("touchHLE", "音频会话:游戏选" + (mix ? "混音(放掉音频焦点)" : "独占(申请音频焦点)"));
    }

    /**
     * [2026-10-29 第十一轮 R11-H-7] 游戏委托拒收输入(如换头像面板拒收纯空格)后,宿主经 SDL_AndroidSendMessage 发来。
     * SDLInputConnection 按自己的 Editable 做差量补退格,不知道游戏没收,之后删字会多删一个真字。
     * restartInput 让输入法重新 onCreateInputConnection,新连接从空文本开始(和刚弹出键盘时一样),键盘不收起。
     * 本方法由 SDLCommandHandler 在 UI 线程调用。
     */
    @Override
    protected boolean onUnhandledMessage(int command, Object param) {
        if (command == COMMAND_NOTIFY_SCHEDULE) {
            schedulePendingReminders();
            return true;
        }
        if (command == COMMAND_NOTIFY_CANCEL) {
            cancelAllReminders();
            return true;
        }
        if (command == COMMAND_AUDIO_CATEGORY) {
            applyAudioCategory(param instanceof Integer && (Integer) param != 0);
            return true;
        }
        if (command == COMMAND_RESTART_INPUT) {
            if (mTextEdit != null) {
                InputMethodManager imm = (InputMethodManager) getSystemService(Context.INPUT_METHOD_SERVICE);
                if (imm != null) {
                    imm.restartInput(mTextEdit);
                }
            }
            return true;
        }
        if (command == COMMAND_PHOTO_SAVED) {
            publishPhotos();
            return true;
        }
        return super.onUnhandledMessage(command, param);
    }
}
