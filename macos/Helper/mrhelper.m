// Tiny helper loaded by /usr/bin/perl (an Apple-signed process, which is the only kind
// macOS 15.4+ lets talk to MediaRemote). Two entry points, selected by perl:
//   mrh_stream  - prints one JSON line per change of the "now playing" state, forever
//   mrh_command - runs one command from the MRH_CMD / MRH_ARG environment variables, then exits
#import <Foundation/Foundation.h>
#import <AppKit/AppKit.h>
#import <dlfcn.h>

typedef void (^InfoBlock)(CFDictionaryRef);
typedef void (^BoolBlock)(Boolean);
typedef void (^PidBlock)(int);
static void (*GetInfo)(dispatch_queue_t, InfoBlock);
static void (*GetPlaying)(dispatch_queue_t, BoolBlock);
static void (*GetPID)(dispatch_queue_t, PidBlock);
static Boolean (*SendCommand)(int, CFDictionaryRef);
static void (*SetElapsed)(double);
static void (*Register)(dispatch_queue_t);

static BOOL load(void) {
    void *h = dlopen("/System/Library/PrivateFrameworks/MediaRemote.framework/MediaRemote", RTLD_NOW);
    if (!h) return NO;
    GetInfo = dlsym(h, "MRMediaRemoteGetNowPlayingInfo");
    GetPlaying = dlsym(h, "MRMediaRemoteGetNowPlayingApplicationIsPlaying");
    GetPID = dlsym(h, "MRMediaRemoteGetNowPlayingApplicationPID");
    SendCommand = dlsym(h, "MRMediaRemoteSendCommand");
    SetElapsed = dlsym(h, "MRMediaRemoteSetElapsedTime");
    Register = dlsym(h, "MRMediaRemoteRegisterForNowPlayingNotifications");
    return GetInfo && GetPlaying && GetPID && SendCommand && SetElapsed && Register;
}

static id str(NSDictionary *d, NSString *k) { id v = d[k]; return [v isKindOfClass:NSString.class] ? v : @""; }
static id num(NSDictionary *d, NSString *k) { id v = d[k]; return [v isKindOfClass:NSNumber.class] ? v : @0; }

static void emit(NSDictionary *line) {
    NSData *data = [NSJSONSerialization dataWithJSONObject:line options:0 error:nil];
    fwrite(data.bytes, 1, data.length, stdout);
    fputc('\n', stdout);
    fflush(stdout);
}

static void snapshot(void) {
    dispatch_queue_t q = dispatch_get_global_queue(QOS_CLASS_UTILITY, 0);
    GetPID(q, ^(int pid) {
        GetPlaying(q, ^(Boolean playing) {
            GetInfo(q, ^(CFDictionaryRef cf) {
                NSDictionary *info = (__bridge NSDictionary *)cf ?: @{};
                NSRunningApplication *app = pid > 0 ? [NSRunningApplication runningApplicationWithProcessIdentifier:pid] : nil;
                NSDate *stamp = [info[@"kMRMediaRemoteNowPlayingInfoTimestamp"] isKindOfClass:NSDate.class]
                    ? info[@"kMRMediaRemoteNowPlayingInfoTimestamp"] : [NSDate date];
                emit(@{
                    @"bundle": app.bundleIdentifier ?: @"",
                    @"name": app.localizedName ?: @"",
                    @"title": str(info, @"kMRMediaRemoteNowPlayingInfoTitle"),
                    @"artist": str(info, @"kMRMediaRemoteNowPlayingInfoArtist"),
                    @"duration": num(info, @"kMRMediaRemoteNowPlayingInfoDuration"),
                    @"elapsed": num(info, @"kMRMediaRemoteNowPlayingInfoElapsedTime"),
                    @"rate": num(info, @"kMRMediaRemoteNowPlayingInfoPlaybackRate"),
                    @"at": @(stamp.timeIntervalSince1970),
                    @"playing": @(playing),
                    @"has": @(info.count > 0),
                });
            });
        });
    });
}

void mrh_stream(void) {
    @autoreleasepool {
        if (!load()) { emit(@{@"error": @"unavailable"}); exit(2); }
        dispatch_queue_t q = dispatch_get_global_queue(QOS_CLASS_UTILITY, 0);
        Register(q);
        // Coalesce bursts of notifications into one snapshot.
        __block BOOL pending = NO;
        void (^changed)(NSNotification *) = ^(NSNotification *n) {
            @synchronized (NSApp ?: (id)NSProcessInfo.processInfo) {
                if (pending) return;
                pending = YES;
            }
            dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 80 * NSEC_PER_MSEC), q, ^{
                @synchronized (NSApp ?: (id)NSProcessInfo.processInfo) { pending = NO; }
                snapshot();
            });
        };
        for (NSString *name in @[
            @"kMRMediaRemoteNowPlayingInfoDidChangeNotification",
            @"kMRMediaRemoteNowPlayingApplicationIsPlayingDidChangeNotification",
            @"kMRMediaRemoteNowPlayingApplicationDidChangeNotification",
            @"kMRMediaRemoteNowPlayingPlaybackQueueChangedNotification"]) {
            [[NSNotificationCenter defaultCenter] addObserverForName:name object:nil queue:nil usingBlock:changed];
        }
        snapshot();
        // Quit when the app that started us goes away.
        pid_t parent = getppid();
        dispatch_source_t watch = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, q);
        dispatch_source_set_timer(watch, DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC, NSEC_PER_SEC);
        dispatch_source_set_event_handler(watch, ^{ if (getppid() != parent) exit(0); });
        dispatch_resume(watch);
        [[NSRunLoop currentRunLoop] run];
    }
}

void mrh_command(void) {
    @autoreleasepool {
        if (!load()) exit(2);
        NSDictionary *env = NSProcessInfo.processInfo.environment;
        int cmd = [env[@"MRH_CMD"] intValue];
        if (cmd == 100) { SetElapsed([env[@"MRH_ARG"] doubleValue]); }
        else { SendCommand(cmd, NULL); }
        usleep(150 * 1000); // let the request leave the process
        exit(0);
    }
}
