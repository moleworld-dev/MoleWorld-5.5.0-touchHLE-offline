/*
 * [MoleWorld 2026-10-29 第十八轮] touchHLE 宿主在 iOS 上用到的系统服务(不属于 SDL 本身)。
 * Rust 侧声明与说明见 src/mole_host.rs。SDL 的 UIKit 后端按通配符编译本目录的 .m,只在 iOS/tvOS 上参与构建。
 */
#include "../../SDL_internal.h"

#if SDL_VIDEO_DRIVER_UIKIT

#import <AVFoundation/AVFoundation.h>
#import <UIKit/UIKit.h>
#import <UserNotifications/UserNotifications.h>
#include <stdatomic.h>

/* ───────────── 音频会话(R18-C-1) ─────────────
 * 原版 CocosDenshion 先问「有没有别的 App 在放音频」,再按结果把会话设成 Ambient(混音、不放背景音乐)或
 * SoloAmbient(独占、放背景音乐)。宿主进程在游戏第一次查询前先以 Ambient 激活会话:SoloAmbient 一激活就会把
 * 别的 App 的音乐停掉,之后再问就永远是「没有」。 */
static int moleworld_audio_prepared = 0;

/* [2026-12-24 第二十轮] 来电、闹钟、Siri、别的 App 独占声音,以及应用在后台被挂起时,系统会停掉我们的会话和输出单元。OpenAL 不知道,
 * 之后一直当自己在放,其实没有声音,要重开游戏。被停过就记下来,等会话重新激活,由 Rust 侧把输出停一次再启动
 * (mole_host.rs 的 restart_audio_after_interruption)。系统不保证一定发「中断结束」;而回到前台时游戏总会重新设一次类别
 * (-[CDAudioManager applicationDidBecomeActive] → setMode:),所以在 SetCategory 里一并处理,也不会抢先激活、
 * 停掉玩家正在听的别的声音。 */
static atomic_int moleworld_audio_interrupted = 0;
static atomic_int moleworld_audio_restart = 0;

static void
MoleWorld_Audio_DidReactivate(void)
{
    if (atomic_exchange(&moleworld_audio_interrupted, 0)) {
        atomic_store(&moleworld_audio_restart, 1);
    }
}

int
MoleWorld_Audio_TakeRestart(void)
{
    return atomic_exchange(&moleworld_audio_restart, 0);
}

/* 激活会话。电话还没放手、「屏幕使用时间」的遮罩刚收起时系统会拒绝,多久放手不一定,之后也不一定再来通知。
 * 原版 -[CDAudioManager audioSessionResumed]@0x2fd740 也是隔半秒再试;它在主线程上硬等,所以只试 10 次,
 * 这里不卡画面,只要没进后台就试到成功。 */
static void
MoleWorld_Audio_Activate(int tried)
{
    static atomic_int retry_pending = 0;
    NSError *err = nil;
    if ([[AVAudioSession sharedInstance] setActive:YES error:&err]) {
        if (tried > 0) {
            NSLog(@"[MoleWorld] 音频会话:重试 %d 次后激活成功", tried);
        }
        MoleWorld_Audio_DidReactivate();
        return;
    }
    atomic_store(&moleworld_audio_interrupted, 1);
    if (atomic_exchange(&retry_pending, 1)) {
        return; /* 下一次已经排上了 */
    }
    if (tried == 0) {
        NSLog(@"[MoleWorld] 音频会话:激活失败,在前台时每秒再试 %@", err);
    }
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC), dispatch_get_main_queue(), ^{
        atomic_store(&retry_pending, 0);
        /* 期间已经激活成功,或者又进了后台(回前台时会重新来过),就不再试 */
        if (atomic_load(&moleworld_audio_interrupted) &&
            [UIApplication sharedApplication].applicationState != UIApplicationStateBackground) {
            MoleWorld_Audio_Activate(tried + 1);
        }
    });
}

static void
MoleWorld_Audio_Prepare(void)
{
    if (moleworld_audio_prepared) {
        return;
    }
    moleworld_audio_prepared = 1;
    AVAudioSession *session = [AVAudioSession sharedInstance];
    NSError *err = nil;
    if (![session setCategory:AVAudioSessionCategoryAmbient error:&err]) {
        NSLog(@"[MoleWorld] 音频会话:初始设为 Ambient 失败 %@", err);
    }
    err = nil;
    if (![session setActive:YES error:&err]) {
        NSLog(@"[MoleWorld] 音频会话:激活失败 %@", err);
    }
    NSNotificationCenter *center = [NSNotificationCenter defaultCenter];
    /* 回前台时才记:锁屏时失活可能排到进后台之后才处理,游戏那时还会设一次类别,提前记会被它用掉 */
    [center addObserverForName:UIApplicationWillEnterForegroundNotification
                        object:nil
                         queue:nil
                    usingBlock:^(NSNotification *note) {
        atomic_store(&moleworld_audio_interrupted, 1);
    }];
    [center addObserverForName:AVAudioSessionInterruptionNotification
                        object:session
                         queue:nil
                    usingBlock:^(NSNotification *note) {
        NSNumber *type = note.userInfo[AVAudioSessionInterruptionTypeKey];
        if (type.unsignedIntegerValue == AVAudioSessionInterruptionTypeBegan) {
            atomic_store(&moleworld_audio_interrupted, 1);
        } else if ([UIApplication sharedApplication].applicationState != UIApplicationStateBackground) {
            /* 拒接来电、关掉闹钟:游戏没离开过前台,不会再设一次类别 */
            MoleWorld_Audio_Activate(0);
        }
    }];
}

int
MoleWorld_Audio_OtherIsPlaying(void)
{
    @autoreleasepool {
        MoleWorld_Audio_Prepare();
        return [AVAudioSession sharedInstance].otherAudioPlaying ? 1 : 0;
    }
}

void
MoleWorld_Audio_SetCategory(int mix_with_others)
{
    @autoreleasepool {
        MoleWorld_Audio_Prepare();
        AVAudioSession *session = [AVAudioSession sharedInstance];
        NSString *category = mix_with_others ? AVAudioSessionCategoryAmbient : AVAudioSessionCategorySoloAmbient;
        NSError *err = nil;
        if (![session setCategory:category error:&err]) {
            /* 电话等占着时设类别也会被拒。照原版 setMode: 不管结果,用原来的类别接着激活 */
            NSLog(@"[MoleWorld] 音频会话:设类别 %@ 失败 %@", category, err);
        }
        MoleWorld_Audio_Activate(0);
    }
}

/* ───────────── 本地通知(R18-C-2) ─────────────
 * 原版切后台时预约「作物成熟 / 作物快枯萎 / 摩尔派遣回来 / 太久没来」四条提醒(UILocalNotification),回前台时全部取消。
 * 原版按 iOS 6 SDK 编译,不需要申请权限;宿主按现行系统要求在第一次预约前申请,玩家拒绝就静默跳过。
 * 提示音 UI_021.wav 在游戏包里,不在宿主 bundle 里,用系统默认提示音。 */
static int moleworld_notify_seq = 0;
/* 每次全部取消加一。申请权限的回调是异步的:切后台马上又回前台时,取消可能先于回调执行,回调里见代数变了就不再添加。 */
static atomic_int moleworld_notify_generation = 0;

/* 取得通知权限后执行 then(granted)(在系统的后台队列上)。
 * 玩家已经答复过:直接按现有结果执行(切后台那一刻预约提醒就走这条)。
 * 还没答复:系统只在应用处于前台活跃状态时才会弹授权框,启动早期场景还没进前台或切后台那一刻申请,请求会被挂起、
 * 授权框不出来、回调也不来,所以放到主线程,应用正活跃就立刻申请,否则等 UIApplicationDidBecomeActiveNotification。 */
static void
MoleWorld_Notify_WithAuthorization(void (^then)(BOOL granted))
{
    UNUserNotificationCenter *center = [UNUserNotificationCenter currentNotificationCenter];
    [center getNotificationSettingsWithCompletionHandler:^(UNNotificationSettings *settings) {
        if (settings.authorizationStatus != UNAuthorizationStatusNotDetermined) {
            if (then) {
                then(settings.authorizationStatus == UNAuthorizationStatusAuthorized ||
                     settings.authorizationStatus == UNAuthorizationStatusProvisional);
            }
            return;
        }
        dispatch_async(dispatch_get_main_queue(), ^{
            void (^request)(void) = ^{
                [center requestAuthorizationWithOptions:(UNAuthorizationOptionAlert | UNAuthorizationOptionSound | UNAuthorizationOptionBadge)
                                      completionHandler:^(BOOL granted, NSError *error) {
                    NSLog(@"[MoleWorld] 本地通知权限:%@", granted ? @"允许" : @"拒绝");
                    if (then) {
                        then(granted);
                    }
                }];
            };
            if ([UIApplication sharedApplication].applicationState == UIApplicationStateActive) {
                request();
                return;
            }
            __block id observer = [[NSNotificationCenter defaultCenter]
                addObserverForName:UIApplicationDidBecomeActiveNotification
                            object:nil
                             queue:[NSOperationQueue mainQueue]
                        usingBlock:^(NSNotification *note) {
                [[NSNotificationCenter defaultCenter] removeObserver:observer];
                observer = nil;
                request();
            }];
        });
    }];
}

void
MoleWorld_Notify_Schedule(double delay_secs, const char *body, const char *action)
{
    if (delay_secs <= 0) {
        return;
    }
    @autoreleasepool {
        NSString *text = body ? [NSString stringWithUTF8String:body] : nil;
        if (text.length == 0) {
            return;
        }
        NSString *identifier = [NSString stringWithFormat:@"moleworld-%d", moleworld_notify_seq++];
        int generation = atomic_load(&moleworld_notify_generation);
        /* 切后台时应用已不活跃:若玩家还没答复过授权,这条要等回到前台答复后才加;已答复过的系统会立刻回调。 */
        MoleWorld_Notify_WithAuthorization(^(BOOL granted) {
            if (!granted || atomic_load(&moleworld_notify_generation) != generation) {
                return;
            }
            UNUserNotificationCenter *center = [UNUserNotificationCenter currentNotificationCenter];
            UNMutableNotificationContent *content = [[UNMutableNotificationContent alloc] init];
            content.body = text;
            content.sound = [UNNotificationSound defaultSound];
            UNTimeIntervalNotificationTrigger *trigger =
                [UNTimeIntervalNotificationTrigger triggerWithTimeInterval:delay_secs repeats:NO];
            UNNotificationRequest *request =
                [UNNotificationRequest requestWithIdentifier:identifier content:content trigger:trigger];
            [center addNotificationRequest:request withCompletionHandler:^(NSError *err) {
                if (err) {
                    NSLog(@"[MoleWorld] 本地通知预约失败 %@", err);
                } else {
                    NSLog(@"[MoleWorld] 本地通知已预约 %@:%.0f 秒后", identifier, delay_secs);
                }
            }];
        });
    }
}

void
MoleWorld_Notify_CancelAll(void)
{
    static int authorization_requested = 0;
    atomic_fetch_add(&moleworld_notify_generation, 1);
    @autoreleasepool {
        UNUserNotificationCenter *center = [UNUserNotificationCenter currentNotificationCenter];
        /* 游戏进村和回前台时都会先全部取消,这时应用在前台。预约发生在切后台那一刻,系统那时未必弹授权框,
         * 第一次的提醒会静默丢掉;所以在第一次取消时就先申请(系统只问一次,之后直接返回结果)。 */
        if (!authorization_requested) {
            authorization_requested = 1;
            MoleWorld_Notify_WithAuthorization(nil);
        }
        [center removeAllPendingNotificationRequests];
        [center removeAllDeliveredNotifications];
    }
}

void
MoleWorld_Notify_SetBadge(int number)
{
    @autoreleasepool {
        if (number < 0) {
            number = 0;
        }
        if (@available(iOS 16.0, *)) {
            [[UNUserNotificationCenter currentNotificationCenter] setBadgeCount:number withCompletionHandler:nil];
        } else {
            dispatch_async(dispatch_get_main_queue(), ^{
                [UIApplication sharedApplication].applicationIconBadgeNumber = number;
            });
        }
    }
}

/* ───────────── 照片进系统相册 ─────────────
 * 原版拍照、魔法密码截图存进系统相册。宿主先把 PNG 写进 Documents/screenshots(「文件」App 可见),再由这里存进「照片」App。
 * 第一次存会弹系统授权框;包里没写用途说明时系统会直接结束进程,所以先查再调。 */
@interface MoleWorldPhotoSaver : NSObject
@end

@implementation MoleWorldPhotoSaver
+ (void)image:(UIImage *)image didFinishSavingWithError:(NSError *)error contextInfo:(void *)contextInfo
{
    if (error) {
        NSLog(@"[MoleWorld] 照片没能存进系统相册 %@", error);
    }
}
@end

void
MoleWorld_Photo_Save(const char *path)
{
    @autoreleasepool {
        NSString *file = path ? [NSString stringWithUTF8String:path] : nil;
        if (file == nil || [[NSBundle mainBundle] objectForInfoDictionaryKey:@"NSPhotoLibraryAddUsageDescription"] == nil) {
            return;
        }
        dispatch_async(dispatch_get_main_queue(), ^{
            UIImage *image = [UIImage imageWithContentsOfFile:file];
            if (image != nil) {
                UIImageWriteToSavedPhotosAlbum(image, [MoleWorldPhotoSaver class],
                                               @selector(image:didFinishSavingWithError:contextInfo:), NULL);
            }
        });
    }
}

#endif /* SDL_VIDEO_DRIVER_UIKIT */
