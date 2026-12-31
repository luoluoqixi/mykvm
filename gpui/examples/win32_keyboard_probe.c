// Standalone, visible, time-limited Win32 comparison. No Rust or GPUI.
// Build from an x64 Visual Studio command prompt:
// cl /TC /std:c17 /utf-8 /W4 /O2 /MT win32_keyboard_probe.c /link user32.lib /SUBSYSTEM:WINDOWS
// Both hooks always pass through. Never inspect key values or raw payloads.
#define UNICODE
#define _UNICODE
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdio.h>

typedef struct {
    unsigned raw, messages, thread, entry, down, up, injected, mismatch;
} Totals;

static HWND panel, label, control[3];
static Totals counts[3];
static HHOOK lowHook, threadHook;
static BOOL active;
// --minimal uses only the top-level window and the low-level observer.
// The window thread handles activation, callback and dispatch serially.
static BOOL minimal;
// --raw-aba: switch only foreground Raw Input registration between groups.
// Keep the same top-level focus, message pump, and WH_KEYBOARD_LL handle.
static BOOL rawComparison;
static BOOL split, stress, isolate;
static HWND observer;
static HANDLE childProcess;
#define HELPER_EDGE (WM_APP + 5)
static int launchObserver(void);
static int stopObserver(void) {
    if (!childProcess) return 0;
    if (observer) PostMessageW(observer,WM_CLOSE,0,0);
    WaitForSingleObject(childProcess,3000);
    DWORD rc=99;
    GetExitCodeProcess(childProcess,&rc);
    printf("helper_exit=%lu\n",rc);
    CloseHandle(childProcess);
    childProcess=NULL;
    observer=NULL;
    return rc!=0;
}
static int group;
static ULONGLONG settle;
static unsigned calls, actions, windowEvents, activations;
static ULONGLONG start, last;
static unsigned maxGap, rawErrors;
static int previous = -1;
static DWORD lastReport;

// --split runs two pass-through observers for the same physical edges.
// The helper receives Raw Input on a message-only window and runs its
// low-level callback on a separate thread, like active MyKVM capture.
#define SWITCH_SINK (WM_APP + 1)
#define READ_CALLS (WM_APP + 2)
#define READ_RAW (WM_APP + 3)
#define READ_ERRORS (WM_APP + 4)
#define SWITCH_WORKER (WM_APP + 6)
static DWORD workerId;
static HANDLE switched;
static volatile LONG switchDone;
static volatile LONG helperCalls;
static DWORD panelPid;
static BOOL watchingPanel(void) {
    DWORD pid = 0;
    return GetForegroundWindow() == panel && GetWindowThreadProcessId(panel,&pid)
        && pid == panelPid;
}

static LRESULT CALLBACK helperHook(int code, WPARAM w, LPARAM l) {
    if (code == HC_ACTION && watchingPanel()) {
        InterlockedIncrement(&helperCalls);
        if (stress) {
            const KBDLLHOOKSTRUCT *e=(const KBDLLHOOKSTRUCT *)l;
            // Forward only time and edge type for matching within this test.
            PostMessageW(panel,HELPER_EDGE,(WPARAM)((w==WM_KEYUP || w==WM_SYSKEYUP) |
                ((e->flags & LLKHF_INJECTED) ? 2 : 0)),(LPARAM)e->time);
        }
    }
    return CallNextHookEx(NULL,code,w,l);
}

static DWORD WINAPI hookWorker(LPVOID ready) {
    MSG msg;
    PeekMessageW(&msg,NULL,0,0,PM_NOREMOVE);
    HHOOK h = NULL;
    if (!isolate) {
        h=SetWindowsHookExW(WH_KEYBOARD_LL,helperHook,GetModuleHandleW(NULL),0);
        if (!h) return 1;
    }
    SetEvent((HANDLE)ready);
    while (GetMessageW(&msg,NULL,0,0)>0) {
        if (isolate && !msg.hwnd && msg.message==SWITCH_WORKER) {
            if (msg.wParam && !h)
                h=SetWindowsHookExW(WH_KEYBOARD_LL,helperHook,GetModuleHandleW(NULL),0);
            else if (!msg.wParam && h && UnhookWindowsHookEx(h)) h=NULL;
            InterlockedExchange(&switchDone,(h!=NULL)==(msg.wParam!=0));
            SetEvent(switched);
        } else DispatchMessageW(&msg);
    }
    return !h || UnhookWindowsHookEx(h) ? 0 : 2;
}

static BOOL registerKeyboard(HWND target) {
    RAWINPUTDEVICE d = {1,6,target ? RIDEV_INPUTSINK : RIDEV_REMOVE,target};
    return RegisterRawInputDevices(&d,1,sizeof d);
}

static LRESULT CALLBACK helperProc(HWND hwnd, UINT msg, WPARAM w, LPARAM l) {
    static BOOL registered;
    static unsigned raw;
    switch (msg) {
    case SWITCH_WORKER:
        if (!isolate || !ResetEvent(switched) ||
            !PostThreadMessageW(workerId,SWITCH_WORKER,w,0) ||
            WaitForSingleObject(switched,300)!=WAIT_OBJECT_0) return 0;
        return InterlockedCompareExchange(&switchDone,0,0);
    case SWITCH_SINK:
        if (!!w != registered && !registerKeyboard(w ? hwnd : NULL)) return 0;
        registered = !!w;
        InterlockedExchange(&helperCalls,0);
        raw = rawErrors = 0;
        return 1;
    case READ_CALLS: return InterlockedCompareExchange(&helperCalls,0,0);
    case READ_RAW: return raw;
    case READ_ERRORS: return rawErrors;
    case WM_INPUT:
        if (watchingPanel()) {
            RAWINPUTHEADER header;
            UINT len = sizeof header;
            if (GetRawInputData((HRAWINPUT)l,RID_HEADER,&header,&len,sizeof header)!=sizeof header)
                ++rawErrors;
            else if (header.dwType==RIM_TYPEKEYBOARD && header.hDevice) ++raw;
        }
        break;
    case WM_TIMER:
        if (!IsWindow(panel) || GetTickCount64()-start >= 180000) DestroyWindow(hwnd);
        return 0;
    case WM_DESTROY:
        if (registered) registerKeyboard(NULL);
        PostQuitMessage(0);
        return 0;
    }
    return DefWindowProcW(hwnd,msg,w,l);
}

static int helper(HINSTANCE module, PWSTR arg) {
    start = GetTickCount64();
    if (swscanf_s(arg,L"%p %lu",&panel,&panelPid)!=2) return 3;
    DWORD pid=0;
    WCHAR name[64];
    if (!GetWindowThreadProcessId(panel,&pid) || pid!=panelPid ||
        !GetClassNameW(panel,name,64) || lstrcmpW(name,L"MyKVMNativeComparison")) return 4;
    WNDCLASSW wc = {0};
    wc.lpfnWndProc=helperProc;
    wc.hInstance=module;
    wc.lpszClassName=L"MyKVMTestSink";
    if (!RegisterClassW(&wc)) return 5;
    HWND sink=CreateWindowW(wc.lpszClassName,L"",0,0,0,0,0,HWND_MESSAGE,NULL,module,NULL);
    if (!sink || !SetTimer(sink,1,200,NULL)) return 6;
    HANDLE ready=CreateEventW(NULL,TRUE,FALSE,NULL);
    if (!ready) return 7;
    if (isolate && !(switched=CreateEventW(NULL,FALSE,FALSE,NULL))) return 7;
    HANDLE worker=CreateThread(NULL,0,hookWorker,ready,0,&workerId);
    if (!worker || WaitForSingleObject(ready,2000)!=WAIT_OBJECT_0) return 8;
    CloseHandle(ready);
    PostMessageW(panel,WM_APP,(WPARAM)sink,0);
    MSG msg;
    while (GetMessageW(&msg,NULL,0,0)>0) DispatchMessageW(&msg);
    PostThreadMessageW(workerId,WM_QUIT,0,0);
    DWORD rc=9;
    if (WaitForSingleObject(worker,2000)==WAIT_OBJECT_0) {
        GetExitCodeThread(worker,&rc);
        if (switched) CloseHandle(switched);
    }
    CloseHandle(worker);
    return (int)rc;
}

static int query(UINT msg, WPARAM w) {
    DWORD_PTR result=0;
    if (!SendMessageTimeoutW(observer,msg,w,0,SMTO_ABORTIFHUNG|SMTO_BLOCK,500,&result)) return -1;
    return (int)result;
}


// --stress. A=single, F=single foreground raw, D=dual, S=dual background
// sink, B=dual foreground raw. The foreground HHOOK is never replaced.
// --isolate keeps the same helper thread alive in P (no hook) and B (hook).
static char trials[]="AFADSBDA";
#define TRIAL_COUNT ((int)sizeof(trials)-1)
#define LIMIT 4096
typedef struct { DWORD time; unsigned up, repeat, used; } Edge;
typedef struct { Edge edges[LIMIT]; unsigned n, injected, overflow; } Stream;
static Stream win, front, back;
static unsigned presses, releases, repeats, focusLoss, coalesced;
static ULONGLONG heldSince, trialStart;
static BOOL frontRaw, waitingRelease;
static void appendEdge(Stream *stream, DWORD time, unsigned flags, unsigned repeat) {
    if (flags & 2) { ++stream->injected; return; }
    if (stream->n>=LIMIT) { ++stream->overflow; return; }
    stream->edges[stream->n++]=(Edge){time,flags&1,repeat,0};
}
static void compareEdges(const char *name, Stream *stream) {
    unsigned gaps[3]={0}, longest=0, current=0, matched=0, first=0, runs=0;
    unsigned down=0,up=0;
    for (unsigned j=0;j<stream->n;++j) {
        stream->edges[j].used=0;
        if (stream->edges[j].up) ++up; else ++down;
    }
    for (unsigned i=0;i<win.n;++i) {
        Edge e=win.edges[i];
        BOOL ok=FALSE;
        for (unsigned j=0;j<stream->n;++j) {
            Edge *candidate=&stream->edges[j];
            if (!candidate->used && candidate->up==e.up && candidate->time==e.time) {
                candidate->used=1;
                ok=TRUE;
                break;
            }
        }
        if (ok) { ++matched; current=0; }
        else {
            if (!first) first=i+1;
            if (!current) ++runs;
            ++gaps[e.up ? 2 : e.repeat];
            if (++current>longest) longest=current;
        }
    }
    printf(" %s=%u down=%u up=%u matched=%u unmatched_press=%u unmatched_repeat=%u unmatched_up=%u extra=%u first=%u runs=%u longest=%u injected=%u overflow=%u",
        name,stream->n,down,up,matched,gaps[0],gaps[1],gaps[2],stream->n-matched,
        first,runs,longest,stream->injected,stream->overflow);
}
static void trialReport(const char *tag) {
    printf("%s group=%d mode=%c ms=%llu window=%u presses=%u repeats=%u releases=%u lost_focus=%u peak_ms=%u front_raw=%u errors=%u coalesced=%u win_overflow=%u",
        tag,group+1,trials[group],GetTickCount64()-trialStart,win.n,presses,repeats,releases,
        focusLoss,maxGap,counts[0].raw,rawErrors,coalesced,win.overflow);
    compareEdges("front",&front);
    if (observer) {
        printf(" helper_actions=%d helper_raw=%d helper_errors=%d",
            query(READ_CALLS,0),query(READ_RAW,0),query(READ_ERRORS,0));
        compareEdges("back",&back);
    }
    puts("");
    fflush(stdout);
}
static BOOL beginTrial(void) {
    char mode=trials[group];
    BOOL dual=(mode=='D' || mode=='S' || mode=='B' || mode=='P');
    BOOL raw=(mode=='F' || mode=='B' || mode=='P');
    if (raw!=frontRaw) {
        RAWINPUTDEVICE d={1,6,raw ? 0 : RIDEV_REMOVE,raw ? panel : NULL};
        if (!RegisterRawInputDevices(&d,1,sizeof d)) return FALSE;
        frontRaw=raw;
    }
    if (dual && !observer && launchObserver()) return FALSE;
    if (!dual && observer && stopObserver()) return FALSE;
    if (dual && isolate && query(SWITCH_WORKER,mode=='B')!=1) return FALSE;
    if (dual && query(SWITCH_SINK,mode=='S')!=1) return FALSE;
    win.n=win.overflow=front.n=front.injected=front.overflow=back.n=back.injected=back.overflow=0;
    heldSince=settle=0;
    waitingRelease=FALSE;
    maxGap=presses=releases=repeats=focusLoss=coalesced=counts[0].raw=rawErrors=0;
    trialStart=last=GetTickCount64();
    previous=-1;
    printf("begin group=%d mode=%c dual=%d raw=%d sink=%d worker_hook=%d\n",
        group+1,mode,dual,raw,mode=='S',dual && mode!='P');
    fflush(stdout);
    return TRUE;
}
static void stressMessage(const MSG *msg) {
    BOOL up=(msg->message==WM_KEYUP || msg->message==WM_SYSKEYUP);
    unsigned repeat=(!up && (msg->lParam & (1L<<30))) ? 1u : 0u;
    unsigned n=LOWORD(msg->lParam);
    if (n>1) coalesced+=n-1;
    appendEdge(&win,msg->time,(unsigned)up,repeat);
    settle=0;
    if (up) {
        ++releases;
        heldSince=0;
        if (waitingRelease || (isolate && releases>=5)) settle=GetTickCount64()+400;
    } else if (!repeat) {
        ++presses;
        heldSince=GetTickCount64();
    } else ++repeats;
}
static BOOL finished;
static void stressTick(ULONGLONG now,DWORD elapsed) {
    if (settle && now>=settle) {
        trialReport("group_end");
        if (group+1==TRIAL_COUNT) {
            finished=TRUE;
            DestroyWindow(panel);
            return;
        }
        ++group;
        if (!beginTrial()) {
            fprintf(stderr,"group setup failed group=%d error=%lu\n",group+1,GetLastError());
            finished=TRUE;
            DestroyWindow(panel);
            return;
        }
        now=GetTickCount64();
    }
    if (previous==(int)active && elapsed-lastReport<125) return;
    previous=(int)active;
    lastReport=elapsed;
    unsigned held=heldSince ? (unsigned)(now-heldSince) : 0;
    if (releases>=5 && held>=5000) waitingRelease=TRUE;
    WCHAR prompt[160],text[512];
    if (isolate) {
        swprintf_s(text,512,L"键盘对照    第 %d / %d 组    剩余 %lu 秒\r\n\r\n"
            L"每组轻按并松开空格 5 次，无需长按。\r\n"
            L"等组号变化再继续，保持窗口焦点。\r\n\r\n"
            L"本组已松开 %u / 5 次    %ls\r\n\r\n"
            L"仅在此窗口内比对次数、方向和时间，不保存键值。",
            group+1,TRIAL_COUNT,180-elapsed/1000,releases,
            !active ? L"请单击窗口继续" : settle ? L"请暂停，正在换组" : L"请轻按空格");
        SetWindowTextW(label,text);
        return;
    }
    if (!active) wcscpy_s(prompt,160,L"请单击此窗口继续。");
    else if (settle) wcscpy_s(prompt,160,L"正在换组，请稍等……");
    else if (waitingRelease) wcscpy_s(prompt,160,L"现在请松开空格，等下一组。");
    else if (releases<5) swprintf_s(prompt,160,L"请轻按并松开空格键 5 次，已完成 %u / 5",releases);
    else swprintf_s(prompt,160,L"请按住空格键，直到提示松开。已按住 %u.%u / 5 秒",held/1000,held%1000/100);
    swprintf_s(text,512,L"键盘长测     第 %d / %d 组      剩余 %lu 秒\r\n\r\n%ls\r\n\r\n"
        L"每组先轻按 5 次，再长按 5 秒。换组时请松手。\r\n"
        L"请留在本窗口，不需要输入任何文字。\r\n\r\n"
        L"本组窗口消息 %u    前台回调 %u    后台回调 %ls\r\n"
        L"仅比对次数、方向和时间，不保存键值。可随时关闭。",
        group+1,TRIAL_COUNT,180-elapsed/1000,prompt,win.n,front.n,observer ? L"统计中" : L"未启用");
    SetWindowTextW(label,text);
}

// All state belongs to the one GetMessageW thread. Count only while the
// diagnostic window is active and one of the three controls has focus.
static int phase(void) {
    if (!active) return -1;
    HWND focus = GetFocus();
    for (int i = 0; i < 3; ++i)
        if (focus && focus == control[i]) return i;
    return -1;
}

static LRESULT CALLBACK low(int code, WPARAM w, LPARAM l) {
    if (minimal) {
        if (active) {
            if (stress && code==HC_ACTION) {
                const KBDLLHOOKSTRUCT *e=(const KBDLLHOOKSTRUCT *)l;
                appendEdge(&front,e->time,(unsigned)(w==WM_KEYUP || w==WM_SYSKEYUP) |
                    ((e->flags & LLKHF_INJECTED) ? 2u : 0u),0);
            }
            ++calls;
            if (code == HC_ACTION) ++actions;
        }
        return CallNextHookEx(NULL, code, w, l);
    }
    if (code == HC_ACTION) {
        int i = phase();
        if (i >= 0) {
            Totals *c = &counts[i];
            ++c->entry;
            if (GetForegroundWindow() != panel) ++c->mismatch;
            if (((const KBDLLHOOKSTRUCT *)l)->flags & LLKHF_INJECTED) ++c->injected;
            else if (w == WM_KEYDOWN || w == WM_SYSKEYDOWN) ++c->down;
            else if (w == WM_KEYUP || w == WM_SYSKEYUP) ++c->up;
        }
    }
    return CallNextHookEx(NULL, code, w, l);
}

static LRESULT CALLBACK local(int code, WPARAM w, LPARAM l) {
    if (code == HC_ACTION) {
        int i = phase();
        if (i >= 0) ++counts[i].thread;
    }
    return CallNextHookEx(NULL, code, w, l);
}

static void report(const char *name, DWORD elapsed) {
    if (minimal) {
        printf("%s ms=%lu active=%d activations=%u window=%u calls=%u actions=%u peak_ms=%u",
            name,elapsed,active,activations,windowEvents,calls,actions,maxGap);
        if (rawComparison) printf(" group=%d raw=%u errors=%u",
            group+1,counts[group].raw,rawErrors);
        if (split && observer && lstrcmpA(name,"done")) {
            printf(" group=%d sink=%d helper_actions=%d helper_raw=%d helper_errors=%d front_raw=%u errors=%u",
                group+1,group%2==0,query(READ_CALLS,0),query(READ_RAW,0),query(READ_ERRORS,0),
                counts[0].raw,rawErrors);
        }
        puts("");
        fflush(stdout);
        return;
    }
    printf("%s ms=%lu focus=%d peak_ms=%u raw_errors=%u", name, elapsed,
           phase() + 1, maxGap, rawErrors);
    for (int i = 0; i < 3; ++i) {
        const Totals *c = &counts[i];
        printf(" %d[raw=%u window=%u thread=%u entry=%u down=%u up=%u injected=%u mismatch=%u]",
               i + 1,c->raw,c->messages,c->thread,c->entry,c->down,c->up,c->injected,c->mismatch);
    }
    puts("");
    fflush(stdout);
}

static void tick(void) {
    ULONGLONG now = GetTickCount64();
    DWORD elapsed = (DWORD)(now - start);
    unsigned gap = (unsigned)(now - last);
    if (gap > maxGap) maxGap = gap;
    last = now;
    int i = minimal ? (int)active : phase();
    if (elapsed >= 180000) {
        DestroyWindow(panel);
        return;
    }
    if (stress) { stressTick(now,elapsed); return; }
    if (split && settle && now >= settle) {
        report("group_end",elapsed);
        if (group == 3) {
            DestroyWindow(panel);
            return;
        }
        ++group;
        if (query(SWITCH_SINK,group%2==0)!=1) {
            fprintf(stderr,"helper switch failed\n");
            DestroyWindow(panel);
            return;
        }
        if (group == 3) {
            RAWINPUTDEVICE d={1,6,0,panel};
            if (!RegisterRawInputDevices(&d,1,sizeof d)) {
                fprintf(stderr,"foreground registration failed\n");
                DestroyWindow(panel);
                return;
            }
        }
        calls=actions=windowEvents=maxGap=0;
        settle=0;
        previous=-1;
    }
    if (rawComparison && settle && now >= settle) {
        report("group_end",elapsed);
        if (group == 2) {
            DestroyWindow(panel);
            return;
        }
        RAWINPUTDEVICE device = {1,6,group == 0 ? 0 : RIDEV_REMOVE,group == 0 ? panel : NULL};
        if (!RegisterRawInputDevices(&device,1,sizeof device)) {
            fprintf(stderr,"raw switch error=%lu\n",GetLastError());
            DestroyWindow(panel);
            return;
        }
        ++group;
        calls = actions = windowEvents = maxGap = 0;
        settle = 0;
        previous = -1;
    }
    if (i == previous && elapsed - lastReport < 1000) return;
    previous = i;
    lastReport = elapsed;
    WCHAR text[512];
    if (split) {
        swprintf_s(text,ARRAYSIZE(text),
            L"前后台对照    第 %d / 4 组    剩余 %lu 秒\r\n\r\n"
            L"请慢按放左 Shift 两次，每次间隔约 1 秒。\r\n"
            L"等组号变化后继续，全程留在此窗口。\r\n\r\n"
            L"仅在本窗口活动时统计次数，不记录键值。\r\n"
            L"完成四组后自动关闭。\r\n\r\n本组窗口消息 %u / 4",
            group+1,180-elapsed/1000,windowEvents);
    } else if (rawComparison) {
        swprintf_s(text, ARRAYSIZE(text),
            L"原生 C 对照    第 %d / 3 组    Raw Input %ls    剩余 %lu 秒\r\n\r\n"
            L"在这里慢按放左 Shift 三次，每次间隔约 1 秒。\r\n"
            L"等组号变化再按下一组，全程留在本窗口。\r\n"
            L"完成三组后窗口自动关闭。只统计数量，不读取键值。\r\n\r\n"
            L"本组窗口消息 %u / 6    低级钩子 %u",
            group+1,group == 1 ? L"开" : L"关",180-elapsed/1000,windowEvents,calls);
    } else if (minimal) {
        swprintf_s(text, ARRAYSIZE(text),
            L"原生 C 精简测试    剩余 %lu 秒\r\n\r\n"
            L"单击窗口白色区域，等 1 秒，再按放左 Shift 三次。\r\n"
            L"每次间隔约 1 秒。完成后可直接关闭。\r\n\r\n"
            L"窗口消息 %u    回调入口 %u\r\n\r\n"
            L"仅在此窗口活动时计数，不读取键值。",
            180-elapsed/1000,windowEvents,calls);
    } else swprintf_s(text, ARRAYSIZE(text),
        L"原生 C / Win32    当前区域 %d    剩余 %lu 秒\r\n"
        L"只统计此窗口的次数，不记录键值。可随时关闭。\r\n\r\n"
        L"依次点左按钮、中间输入框、右按钮。每次点完等 1 秒，\r\n"
        L"再轻按放左 Shift 三次，每次间隔约 1 秒。无需打字。\r\n\r\n"
        L"原始输入      ① %u       ② %u       ③ %u\r\n"
        L"普通钩子      ① %u       ② %u       ③ %u\r\n"
        L"低级钩子      ① %u       ② %u       ③ %u",
        i+1,180-elapsed/1000, counts[0].raw,counts[1].raw,counts[2].raw,
        counts[0].thread,counts[1].thread,counts[2].thread,
        counts[0].entry,counts[1].entry,counts[2].entry);
    SetWindowTextW(label, text);
    report("sample", elapsed);
    maxGap = 0;
}

static LRESULT CALLBACK windowProc(HWND hwnd, UINT msg, WPARAM w, LPARAM l) {
    switch (msg) {
    case HELPER_EDGE:
        if (stress && observer) appendEdge(&back,(DWORD)l,(unsigned)w,0);
        return 0;
    case WM_ACTIVATE:
        if (stress && active && LOWORD(w)==WA_INACTIVE) {
            ++focusLoss;
            heldSince=0;
        }
        active = LOWORD(w) != WA_INACTIVE;
        if (active) ++activations;
        break;
    case WM_INPUT: {
        int i = (stress || split) ? (active ? 0 : -1) : rawComparison ? (active ? group : -1) : phase();
        if (i >= 0) {
            RAWINPUTHEADER header;
            UINT len = sizeof header;
            if (GetRawInputData((HRAWINPUT)l, RID_HEADER, &header, &len, sizeof header) != sizeof header)
                ++rawErrors;
            else if (header.dwType == RIM_TYPEKEYBOARD && header.hDevice)
                ++counts[i].raw;
        }
        break; // DefWindowProc performs foreground raw input cleanup.
    }
    case WM_TIMER:
        if (w == 1) tick();
        return 0;
    case WM_DESTROY:
        if (stress && !finished) trialReport("partial");
        active = FALSE;
        KillTimer(hwnd, 1);
        PostQuitMessage(0);
        return 0;
    }
    return DefWindowProcW(hwnd, msg, w, l);
}

static int fail(const char *where) {
    DWORD error = GetLastError();
    fprintf(stderr, "%s error=%lu\n", where, error);
    return 1;
}

static int launchObserver(void) {
    WCHAR path[MAX_PATH], cmd[512];
    STARTUPINFOW si={0};
    PROCESS_INFORMATION pi={0};
    si.cb=sizeof si;
    if (!GetModuleFileNameW(NULL,path,MAX_PATH)) return fail("module");
    swprintf_s(cmd,512,L"\"%ls\" %ls %p %lu",path,isolate ? L"--toggle-helper" :
        stress ? L"--stress-helper" : L"--helper",panel,GetCurrentProcessId());
    if (!CreateProcessW(path,cmd,NULL,NULL,FALSE,0,NULL,NULL,&si,&pi)) return fail("helper");
    CloseHandle(pi.hThread);
    childProcess=pi.hProcess;
    MSG ready;
    ULONGLONG limit=GetTickCount64()+3500;
    while (GetTickCount64()<limit) {
        if (PeekMessageW(&ready,panel,WM_APP,WM_APP,PM_REMOVE)) {
            DWORD pid=0;
            GetWindowThreadProcessId((HWND)ready.wParam,&pid);
            if (pid==pi.dwProcessId) { observer=(HWND)ready.wParam; break; }
        }
        if (WaitForSingleObject(childProcess,10)!=WAIT_TIMEOUT) break;
    }
    return observer ? 0 : fail("helper ready");
}

int WINAPI wWinMain(HINSTANCE module, HINSTANCE prev, PWSTR args, int show) {
    (void)prev; (void)show;
    if (wcsncmp(args,L"--helper ",9)==0) return helper(module,args+9);
    isolate=wcsncmp(args,L"--toggle-helper ",16)==0;
    if (isolate || wcsncmp(args,L"--stress-helper ",16)==0) {
        stress=TRUE;
        return helper(module,args+16);
    }
    isolate=lstrcmpW(args,L"--isolate")==0;
    if (isolate) strcpy_s(trials,sizeof trials,"FPBPBPFA");
    stress = isolate || lstrcmpW(args,L"--stress")==0;
    split = lstrcmpW(args,L"--split")==0;
    rawComparison = lstrcmpW(args,L"--raw-aba") == 0;
    minimal = stress || split || rawComparison || lstrcmpW(args,L"--minimal") == 0;
    WNDCLASSW wc = {0};
    wc.lpfnWndProc = windowProc;
    wc.hInstance = module;
    wc.hCursor = LoadCursorW(NULL, IDC_ARROW);
    wc.hbrBackground = (HBRUSH)(COLOR_WINDOW + 1);
    wc.lpszClassName = L"MyKVMNativeComparison";
    if (!RegisterClassW(&wc)) return fail("RegisterClass");
    panel = CreateWindowW(wc.lpszClassName,isolate ? L"原生 C 键盘开关对照" : stress ? L"原生 C 键盘长测" : split ? L"原生 C 前后台对照" : rawComparison ? L"原生 C 三组对照" :
        minimal ? L"原生 C 精简测试" : L"键盘对照 · 原生 C 测试",
        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
        CW_USEDEFAULT,CW_USEDEFAULT,590,375,NULL,NULL,module,NULL);
    if (!panel) return fail("panel");
    label = CreateWindowW(L"STATIC",L"",WS_CHILD|WS_VISIBLE,18,16,548,205,panel,NULL,module,NULL);
    if (!label) return fail("label");
    if (!minimal) {
        for (int i=0; i<3; ++i) {
            control[i] = CreateWindowExW(i==1 ? WS_EX_CLIENTEDGE : 0,
                i==1 ? L"EDIT" : L"BUTTON", i==0 ? L"① 左按钮" : i==1 ? L"" : L"③ 右按钮",
                WS_VISIBLE|WS_CHILD|WS_TABSTOP,20+181*i,230,165,36,panel,NULL,module,NULL);
            if (!control[i]) return fail("control");
        }
        RAWINPUTDEVICE device = {1,6,0,panel};
        if (!RegisterRawInputDevices(&device,1,sizeof device)) return fail("raw");
        threadHook = SetWindowsHookExW(WH_KEYBOARD,local,NULL,GetCurrentThreadId());
        if (!threadHook) return fail("WH_KEYBOARD");
    }
    lowHook = SetWindowsHookExW(WH_KEYBOARD_LL,low,module,0);
    if (!lowHook) return fail("WH_KEYBOARD_LL");
    if (split && (launchObserver() || query(SWITCH_SINK,1)!=1)) return fail("start sink");
    start = last = GetTickCount64();
    if (!SetTimer(panel,1,25,NULL)) return fail("timer");
    if (stress && !beginTrial()) return fail("stress");
    puts(isolate ? "ready isolate=FPBPBPFA" : stress ? "ready stress=AFADSBDA" : split ? "ready native=MSVC raw=background-off-background-foreground both_hooks=ok" :
        rawComparison ? "ready native=MSVC raw=off-on-off thread_hook=off low_hook=ok" :
        minimal ? "ready native=MSVC raw=off thread_hook=off low_hook=ok" :
        "ready native=MSVC raw=foreground thread_hook=ok low_hook=ok");
    fflush(stdout);
    ShowWindow(panel,SW_SHOWNORMAL);
    MSG msg;
    BOOL result;
    while ((result = GetMessageW(&msg,NULL,0,0)) > 0) {
        if (msg.message == WM_KEYDOWN || msg.message == WM_KEYUP ||
            msg.message == WM_SYSKEYDOWN || msg.message == WM_SYSKEYUP) {
            if (minimal && msg.hwnd == panel) {
                if (stress && active) stressMessage(&msg);
                ++windowEvents;
                if (((rawComparison && windowEvents >= 6) || (split && windowEvents >= 4)) &&
                    (msg.message == WM_KEYUP || msg.message == WM_SYSKEYUP)) {
                    // Allow queued WM_INPUT for this release to drain before switching.
                    settle = GetTickCount64() + 300;
                }
            }
            else for (int i=0; i<3; ++i)
                if (msg.hwnd == control[i]) ++counts[i].messages;
        }
        // No TranslateMessage: this test only counts edges, never characters.
        DispatchMessageW(&msg);
    }
    if (result == -1) return fail("GetMessage");
    BOOL removedLow = UnhookWindowsHookEx(lowHook);
    BOOL removedThread = threadHook ? UnhookWindowsHookEx(threadHook) : -1;
    if (!stress) report("done",(DWORD)(GetTickCount64()-start));
    printf("removed low=%d thread=%d\n",removedLow,removedThread);
    return stopObserver();
}
