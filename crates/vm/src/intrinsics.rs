//! Natives the VM implements itself: the methods of `string`, `char`, the
//! parsers (`int.Parse`), the looper's queue and messages between
//! processes, the system's services (`Vm::system`, with the permission
//! `apps`), the app's own files (`Vm::files`) and the screen's display list, declared `extern` in the
//! framework (`lib/String.fr`, `Char.fr`, `Int.fr`, `Float.fr`, `Looper.fr`,
//! `Process.fr`, `System.fr`, `Files.fr`, `Screen.fr`) and resolved before the host's
//! natives.
//! Each has a fixed signature the loader checks, since the code trusts it
//! (a returned handle must be a reference to the collector).

use alloc::string::String;
use alloc::vec::Vec;
use ferrite_format::{Kind, MethodDef, TypeRef};

use crate::{Fault, Number, Vm, builtin, format_number, read_str};

/// The longest side of an image made of pixels (`Image.FromPixels`).
const IMAGE_SIDE: i32 = 8192;

/// Set in `Native::id` for an intrinsic (the rest: its index in `TABLE`).
pub const BIT: u32 = 0x8000_0000;

#[derive(Clone, Copy)]
pub(crate) enum Op {
    Substring,
    IndexOf,
    LastIndexOf,
    Contains,
    StartsWith,
    EndsWith,
    ToUpper,
    ToLower,
    Trim,
    Replace,
    Split,
    CompareTo,
    Join,
    FromChars,
    ToChars,
    FromUtf8,
    ToUtf8,
    ParseInt,
    ParseFloat,
    FormatInt,
    FormatFloat,
    IsDigit,
    IsLetter,
    IsWhiteSpace,
    IsUpper,
    IsLower,
    CharToUpper,
    CharToLower,
    IsolateStart,
    IsolateSend,
    IsolateStop,
    IsolateAlive,
    IsolateUp,
    IsolateInside,
    ThreadStart,
    ThreadSleep,
    ThreadYield,
    ThreadJoin,
    ThreadAlive,
    ThreadCurrent,
    LockEnter,
    LockExit,
    LockHeld,
    LockWait,
    LockPulse,
    Post,
    PostDelayed,
    PostFrame,
    PostMicrotask,
    Resume,
    Quit,
    SetHandler,
    Millis,
    Exp,
    Sqrt,
    Sin,
    Cos,
    ProcessId,
    CopyBytes,
    ServiceAdd,
    ServiceGet,
    Transact,
    ReplyBytes,
    ReplyRefs,
    ReplyError,
    ReplyWith,
    CallingPid,
    ProxyAlive,
    ProxyLink,
    ProxyUnlink,
    SendShared,
    Received,
    MemoryMake,
    MemorySize,
    MemoryWritable,
    MemoryGetByte,
    MemorySetByte,
    MemoryGetInt,
    MemorySetInt,
    MemoryRead,
    MemoryWrite,
    MemoryReadInts,
    MemoryWriteInts,
    Send,
    InputTime,
    SystemStart,
    SystemFront,
    SystemHome,
    SystemRecents,
    DeviceInfo,
    PackageIds,
    PackageDescribe,
    PackageUninstall,
    PackageClear,
    PackageStop,
    PackagePermission,
    ClockSeconds,
    ClockFraction,
    SettingGet,
    SettingSet,
    ClipGet,
    ClipSet,
    NotifyPost,
    NotifyCancel,
    NotifyList,
    NotifyOpen,
    NotifyDismiss,
    BarExpand,
    PowerAsk,
    FileRead,
    FileWrite,
    FileDelete,
    FileList,
    FileSize,
    FileReadAt,
    FileWriteAt,
    FileSetLength,
    StorageAccess,
    StorageList,
    StorageInfo,
    StorageRead,
    StorageWrite,
    StorageSetLength,
    StorageMakeDir,
    StorageDelete,
    StorageMove,
    ScreenWidth,
    ScreenHeight,
    ScreenInset,
    ScreenClear,
    FillRect,
    ScreenShow,
    ScreenToBack,
    DrawText,
    TextWidth,
    TextAscent,
    LineHeight,
    ImageDecode,
    ImageDecodeBytes,
    ImagePixels,
    ResourceRead,
    ImageWidth,
    ImageHeight,
    ImageFrames,
    ImageDelay,
    ImageLoops,
    ImageFrame,
    ImageShowFrame,
    SoundDecode,
    SoundDecodeBytes,
    SoundTone,
    SoundMillis,
    SoundPlay,
    SoundStop,
    SoundPlaying,
    VibratorHas,
    Vibrate,
    HttpBegin,
    HttpStatus,
    HttpError,
    HttpHeaders,
    HttpBody,
    HttpUrl,
    HttpEnd,
    DrawImage,
    DrawImageScaled,
    SetPaint,
    SetGradient,
    ClearGradient,
    ShapeRect,
    ShapeRoundRect,
    ShapeOval,
    ShapeArc,
    ShapeLine,
    ClipRect,
    Save,
    Restore,
    PathData,
    ClipPathData,
    Translate,
    Scale,
    Rotate,
    ViewRecord,
    ViewRecorded,
    ViewPlace,
    ViewTransform,
    ViewLayer,
    ViewDraw,
    ViewShow,
    FromCharRange,
    SqlOpen,
    SqlClose,
    SqlExec,
    SqlError,
    SqlChanges,
    SqlLastRowId,
    SqlAutocommit,
    SqlPrepare,
    SqlStep,
    SqlReset,
    SqlClear,
    SqlFinalize,
    SqlStmtError,
    SqlBindInt,
    SqlBindFloat,
    SqlBindString,
    SqlBindBlob,
    SqlBindNull,
    SqlParamCount,
    SqlParamIndex,
    SqlColCount,
    SqlColName,
    SqlColType,
    SqlColFits,
    SqlColInt,
    SqlColFloat,
    SqlColString,
    SqlColBlob,
    ExceptionTrace,
}

/// A parameter / return type: kind and array dimensions.
type T = (Kind, u8);
const S: T = (Kind::Str, 0);
const I: T = (Kind::Int, 0);
const B: T = (Kind::Bool, 0);
const F: T = (Kind::Float, 0);
const C: T = (Kind::Char, 0);
const SS: T = (Kind::Str, 1);
const CS: T = (Kind::Char, 1);
const BS: T = (Kind::Byte, 1);
const V: T = (Kind::Void, 0);
const IS: T = (Kind::Int, 1);
const FS: T = (Kind::Float, 1);
/// an object (an `Action`: checked when called)
const R: T = (Kind::Ref, 0);
/// an array of objects
const RS: T = (Kind::Ref, 1);

const STR: &str = "Ferrite.String";
const CHR: &str = "Ferrite.Char";
const LOOPER: &str = "Ferrite.Looper";
const CONTINUATION: &str = crate::CONTINUATION;
const THREAD: &str = "Ferrite.Thread";
const LOCK: &str = "Ferrite.Lock";
const PROCESS: &str = "Ferrite.Process";
const SYSTEM: &str = "Ferrite.System";
const SCREEN: &str = "Ferrite.Screen";
const FILES: &str = "Ferrite.Files";
const STORAGE: &str = "Ferrite.Storage";
const SETTINGS: &str = "Ferrite.Settings";
const PACKAGES: &str = "Ferrite.PackageManager";
const IMAGE: &str = "Ferrite.Image";
const MEMORY: &str = "Ferrite.SharedMemory";
const VIEW: &str = "Ferrite.View";
const SOUND: &str = "Ferrite.Sound";
const VIBRATOR: &str = "Ferrite.Vibrator";
const HTTP: &str = "Ferrite.HttpCall";
const ISOLATE: &str = crate::isolate::ISOLATE;
const SQL_DB: &str = "Ferrite.SqliteDatabase";
const SQL_ST: &str = "Ferrite.SqliteStatement";
const NOTIFICATIONS: &str = "Ferrite.Notifications";

/// class, method, op, parameters, return
const TABLE: &[(&str, &str, Op, &[T], T)] = &[
    (STR, "Substring", Op::Substring, &[S, I, I], S),
    (STR, "IndexOf", Op::IndexOf, &[S, S], I),
    (STR, "LastIndexOf", Op::LastIndexOf, &[S, S], I),
    (STR, "Contains", Op::Contains, &[S, S], B),
    (STR, "StartsWith", Op::StartsWith, &[S, S], B),
    (STR, "EndsWith", Op::EndsWith, &[S, S], B),
    (STR, "ToUpper", Op::ToUpper, &[S], S),
    (STR, "ToLower", Op::ToLower, &[S], S),
    (STR, "Trim", Op::Trim, &[S], S),
    (STR, "Replace", Op::Replace, &[S, S, S], S),
    (STR, "Split", Op::Split, &[S, C], SS),
    (STR, "CompareTo", Op::CompareTo, &[S, S], I),
    (STR, "Join", Op::Join, &[S, SS], S),
    (STR, "FromChars", Op::FromChars, &[CS], S),
    (STR, "FromCharRange", Op::FromCharRange, &[CS, I, I], S),
    (SQL_DB, "OpenOf", Op::SqlOpen, &[R, S], I),
    (SQL_DB, "CloseOf", Op::SqlClose, &[R], V),
    (SQL_DB, "ExecOf", Op::SqlExec, &[R, S], I),
    (SQL_DB, "ErrorOf", Op::SqlError, &[R], S),
    (SQL_DB, "ChangesOf", Op::SqlChanges, &[R], I),
    (SQL_DB, "LastRowIdOf", Op::SqlLastRowId, &[R], I),
    (SQL_DB, "AutocommitOf", Op::SqlAutocommit, &[R], B),
    (SQL_ST, "PrepareOf", Op::SqlPrepare, &[R, R, S], I),
    (SQL_ST, "StepOf", Op::SqlStep, &[R], I),
    (SQL_ST, "ResetOf", Op::SqlReset, &[R], V),
    (SQL_ST, "ClearOf", Op::SqlClear, &[R], V),
    (SQL_ST, "FinalizeOf", Op::SqlFinalize, &[R], V),
    (SQL_ST, "ErrorOf", Op::SqlStmtError, &[R], S),
    (SQL_ST, "BindIntOf", Op::SqlBindInt, &[R, I, I], I),
    (SQL_ST, "BindFloatOf", Op::SqlBindFloat, &[R, I, F], I),
    (SQL_ST, "BindStringOf", Op::SqlBindString, &[R, I, S], I),
    (SQL_ST, "BindBlobOf", Op::SqlBindBlob, &[R, I, BS], I),
    (SQL_ST, "BindNullOf", Op::SqlBindNull, &[R, I], I),
    (SQL_ST, "ParameterCountOf", Op::SqlParamCount, &[R], I),
    (SQL_ST, "ParameterIndexOf", Op::SqlParamIndex, &[R, S], I),
    (SQL_ST, "ColumnCountOf", Op::SqlColCount, &[R], I),
    (SQL_ST, "ColumnNameOf", Op::SqlColName, &[R, I], S),
    (SQL_ST, "ColumnTypeOf", Op::SqlColType, &[R, I], I),
    (SQL_ST, "ColumnFitsOf", Op::SqlColFits, &[R, I], B),
    (SQL_ST, "ColumnIntOf", Op::SqlColInt, &[R, I], I),
    (SQL_ST, "ColumnFloatOf", Op::SqlColFloat, &[R, I], F),
    (SQL_ST, "ColumnStringOf", Op::SqlColString, &[R, I], S),
    (SQL_ST, "ColumnBlobOf", Op::SqlColBlob, &[R, I], BS),
    (STR, "ToChars", Op::ToChars, &[S], CS),
    (STR, "FromUtf8", Op::FromUtf8, &[BS], S),
    (STR, "ToUtf8", Op::ToUtf8, &[S], BS),
    ("Ferrite.Int", "Parse", Op::ParseInt, &[S], I),
    ("Ferrite.Float", "Parse", Op::ParseFloat, &[S], F),
    ("Ferrite.Int", "Format", Op::FormatInt, &[I, S], S),
    ("Ferrite.Float", "Format", Op::FormatFloat, &[F, S], S),
    (CHR, "IsDigit", Op::IsDigit, &[C], B),
    (CHR, "IsLetter", Op::IsLetter, &[C], B),
    (CHR, "IsWhiteSpace", Op::IsWhiteSpace, &[C], B),
    (CHR, "IsUpper", Op::IsUpper, &[C], B),
    (CHR, "IsLower", Op::IsLower, &[C], B),
    (CHR, "ToUpper", Op::CharToUpper, &[C], C),
    (CHR, "ToLower", Op::CharToLower, &[C], C),
    (THREAD, "StartOf", Op::ThreadStart, &[R, B], I),
    (THREAD, "Sleep", Op::ThreadSleep, &[I], V),
    (THREAD, "Yield", Op::ThreadYield, &[], V),
    (THREAD, "JoinOf", Op::ThreadJoin, &[I, I], B),
    (THREAD, "AliveOf", Op::ThreadAlive, &[I], B),
    (THREAD, "CurrentId", Op::ThreadCurrent, &[], I),
    (LOCK, "EnterOf", Op::LockEnter, &[R, B], B),
    (LOCK, "ExitOf", Op::LockExit, &[R], B),
    (LOCK, "HeldOf", Op::LockHeld, &[R], B),
    (LOCK, "WaitOf", Op::LockWait, &[R, I], I),
    (LOCK, "PulseOf", Op::LockPulse, &[R, B], B),
    (LOOPER, "Post", Op::Post, &[R], V),
    (LOOPER, "PostDelayed", Op::PostDelayed, &[I, R], V),
    (LOOPER, "PostFrame", Op::PostFrame, &[R], V),
    (LOOPER, "PostMicrotask", Op::PostMicrotask, &[R], V),
    (CONTINUATION, "ResumeOf", Op::Resume, &[R], V),
    (LOOPER, "Quit", Op::Quit, &[], V),
    (LOOPER, "SetHandler", Op::SetHandler, &[R], V),
    (LOOPER, "Millis", Op::Millis, &[], I),
    ("Ferrite.Math", "Exp", Op::Exp, &[F], F),
    ("Ferrite.Math", "Sqrt", Op::Sqrt, &[F], F),
    ("Ferrite.Math", "Sin", Op::Sin, &[F], F),
    ("Ferrite.Math", "Cos", Op::Cos, &[F], F),
    (ISOLATE, "StartOf", Op::IsolateStart, &[R, S], I),
    (ISOLATE, "SendOf", Op::IsolateSend, &[I, I, I, S, R, B], B),
    (ISOLATE, "StopOf", Op::IsolateStop, &[I], V),
    (ISOLATE, "AliveOf", Op::IsolateAlive, &[I], B),
    (ISOLATE, "ToParentOf", Op::IsolateUp, &[I, I, S, R, B], B),
    (ISOLATE, "Inside", Op::IsolateInside, &[], B),
    (PROCESS, "Id", Op::ProcessId, &[], I),
    (PROCESS, "Send", Op::Send, &[I, I, I, S], B),
    (PROCESS, "SendSharedOf", Op::SendShared, &[I, I, I, S, R, B], B),
    ("Ferrite.Parcel", "CopyBytes", Op::CopyBytes, &[BS, I, BS, I, I], V),
    ("Ferrite.ServiceManager", "AddOf", Op::ServiceAdd, &[S, R], B),
    ("Ferrite.ServiceManager", "GetOf", Op::ServiceGet, &[S], R),
    ("Ferrite.BinderProxy", "TransactOf", Op::Transact, &[R, I, BS, I, RS, I, B], I),
    ("Ferrite.BinderProxy", "TakeReplyBytes", Op::ReplyBytes, &[], BS),
    ("Ferrite.BinderProxy", "TakeReplyRefs", Op::ReplyRefs, &[], RS),
    ("Ferrite.BinderProxy", "TakeReplyError", Op::ReplyError, &[], S),
    ("Ferrite.BinderProxy", "AliveOf", Op::ProxyAlive, &[R], B),
    ("Ferrite.BinderProxy", "LinkOf", Op::ProxyLink, &[R, R], B),
    ("Ferrite.BinderProxy", "UnlinkOf", Op::ProxyUnlink, &[R, R], B),
    ("Ferrite.Binder", "ReplyOf", Op::ReplyWith, &[BS, I, RS, I], V),
    ("Ferrite.Binder", "CallingPid", Op::CallingPid, &[], I),
    (MEMORY, "TakeReceived", Op::Received, &[R], B),
    (MEMORY, "MakeOf", Op::MemoryMake, &[R, I], B),
    (MEMORY, "SizeOf", Op::MemorySize, &[R], I),
    (MEMORY, "WritableOf", Op::MemoryWritable, &[R], B),
    (MEMORY, "GetByteOf", Op::MemoryGetByte, &[R, I], I),
    (MEMORY, "SetByteOf", Op::MemorySetByte, &[R, I, I], V),
    (MEMORY, "GetIntOf", Op::MemoryGetInt, &[R, I], I),
    (MEMORY, "SetIntOf", Op::MemorySetInt, &[R, I, I], V),
    (MEMORY, "ReadOf", Op::MemoryRead, &[R, I, BS, I, I], V),
    (MEMORY, "WriteOf", Op::MemoryWrite, &[R, I, BS, I, I], V),
    (MEMORY, "ReadIntsOf", Op::MemoryReadInts, &[R, I, IS, I, I], V),
    (MEMORY, "WriteIntsOf", Op::MemoryWriteInts, &[R, I, IS, I, I], V),
    ("Ferrite.Input", "Time", Op::InputTime, &[], I),
    (SYSTEM, "Start", Op::SystemStart, &[S], I),
    (SYSTEM, "Front", Op::SystemFront, &[I], B),
    (SYSTEM, "Home", Op::SystemHome, &[], V),
    (SYSTEM, "Recents", Op::SystemRecents, &[], V),
    ("Ferrite.Device", "Info", Op::DeviceInfo, &[S], S),
    (PACKAGES, "Ids", Op::PackageIds, &[], SS),
    (PACKAGES, "Describe", Op::PackageDescribe, &[S], S),
    (PACKAGES, "UninstallPackage", Op::PackageUninstall, &[S], S),
    (PACKAGES, "ClearPackageData", Op::PackageClear, &[S], B),
    (PACKAGES, "StopPackage", Op::PackageStop, &[S], I),
    (PACKAGES, "SetPackagePermission", Op::PackagePermission, &[S, S, B], B),
    ("Ferrite.Exception", "TraceOf", Op::ExceptionTrace, &[IS], S),
    ("Ferrite.Clock", "Seconds", Op::ClockSeconds, &[], I),
    ("Ferrite.Clock", "Fraction", Op::ClockFraction, &[], I),
    (SETTINGS, "Get", Op::SettingGet, &[S], S),
    (SETTINGS, "SetValue", Op::SettingSet, &[S, S], B),
    ("Ferrite.Clipboard", "GetText", Op::ClipGet, &[], S),
    ("Ferrite.Clipboard", "SetText", Op::ClipSet, &[S], V),
    (NOTIFICATIONS, "Post", Op::NotifyPost, &[I, S, S], B),
    (NOTIFICATIONS, "CancelOf", Op::NotifyCancel, &[I, B], V),
    (NOTIFICATIONS, "ListOf", Op::NotifyList, &[], SS),
    (NOTIFICATIONS, "OpenOf", Op::NotifyOpen, &[S, I], B),
    (NOTIFICATIONS, "DismissOf", Op::NotifyDismiss, &[S, I], V),
    ("Ferrite.StatusBar", "ExpandOf", Op::BarExpand, &[I], B),
    ("Ferrite.PowerManager", "Ask", Op::PowerAsk, &[B], B),
    (FILES, "ReadFile", Op::FileRead, &[S], BS),
    (FILES, "WriteFile", Op::FileWrite, &[S, BS], B),
    (FILES, "DeleteFile", Op::FileDelete, &[S], B),
    (FILES, "ListFiles", Op::FileList, &[], SS),
    (FILES, "SizeOf", Op::FileSize, &[S], I),
    (FILES, "ReadPart", Op::FileReadAt, &[S, I, I], BS),
    (FILES, "WritePart", Op::FileWriteAt, &[S, I, BS, I, I], B),
    (FILES, "SetLengthOf", Op::FileSetLength, &[S, I], B),
    (STORAGE, "Access", Op::StorageAccess, &[S], I),
    (STORAGE, "ListOf", Op::StorageList, &[S], SS),
    (STORAGE, "InfoOf", Op::StorageInfo, &[S], S),
    (STORAGE, "ReadOf", Op::StorageRead, &[S, I, I], BS),
    (STORAGE, "WriteOf", Op::StorageWrite, &[S, I, BS, I, I], B),
    (STORAGE, "SetLengthOf", Op::StorageSetLength, &[S, I], B),
    (STORAGE, "MakeDirOf", Op::StorageMakeDir, &[S], B),
    (STORAGE, "DeleteOf", Op::StorageDelete, &[S], B),
    (STORAGE, "MoveOf", Op::StorageMove, &[S, S], B),
    (SCREEN, "Width", Op::ScreenWidth, &[], I),
    (SCREEN, "Height", Op::ScreenHeight, &[], I),
    (SCREEN, "Inset", Op::ScreenInset, &[I], I),
    (SCREEN, "Clear", Op::ScreenClear, &[I], V),
    (SCREEN, "FillRect", Op::FillRect, &[I, I, I, I, I], V),
    (SCREEN, "Show", Op::ScreenShow, &[], V),
    (SCREEN, "ToBack", Op::ScreenToBack, &[], B),
    (SCREEN, "DrawText", Op::DrawText, &[I, I, S, I, I], V),
    (SCREEN, "TextWidth", Op::TextWidth, &[S, I], I),
    (SCREEN, "TextAscent", Op::TextAscent, &[I], I),
    (SCREEN, "LineHeight", Op::LineHeight, &[I], I),
    (SCREEN, "DrawImage", Op::DrawImage, &[R, I, I], V),
    (
        SCREEN,
        "DrawImageScaled",
        Op::DrawImageScaled,
        &[R, I, I, I, I],
        V,
    ),
    (SCREEN, "SetPaint", Op::SetPaint, &[I, I, F, I, I], V),
    (
        SCREEN,
        "SetGradient",
        Op::SetGradient,
        &[F, F, F, F, IS, FS],
        V,
    ),
    (SCREEN, "ClearGradient", Op::ClearGradient, &[], V),
    (SCREEN, "Rect", Op::ShapeRect, &[F, F, F, F], V),
    (
        SCREEN,
        "RoundRect",
        Op::ShapeRoundRect,
        &[F, F, F, F, F, F],
        V,
    ),
    (SCREEN, "Oval", Op::ShapeOval, &[F, F, F, F], V),
    (SCREEN, "Arc", Op::ShapeArc, &[F, F, F, F, F, F, B], V),
    (SCREEN, "Line", Op::ShapeLine, &[F, F, F, F], V),
    (SCREEN, "ClipRect", Op::ClipRect, &[F, F, F, F], V),
    (SCREEN, "Save", Op::Save, &[], V),
    (SCREEN, "PathData", Op::PathData, &[IS, I, FS, I, I], V),
    (SCREEN, "ClipPathData", Op::ClipPathData, &[IS, I, FS, I, I], V),
    (SCREEN, "Restore", Op::Restore, &[], V),
    (SCREEN, "Translate", Op::Translate, &[F, F], V),
    (SCREEN, "Scale", Op::Scale, &[F, F], V),
    (SCREEN, "Rotate", Op::Rotate, &[F], V),
    (VIEW, "Record", Op::ViewRecord, &[R], V),
    (VIEW, "Recorded", Op::ViewRecorded, &[], V),
    (VIEW, "Place", Op::ViewPlace, &[R, I, I, I, I, B], V),
    (
        VIEW,
        "Transform",
        Op::ViewTransform,
        &[R, F, F, F, F, F, F, F, F],
        V,
    ),
    (VIEW, "SetLayer", Op::ViewLayer, &[R, B], V),
    (VIEW, "DrawNode", Op::ViewDraw, &[R], V),
    (VIEW, "ShowNode", Op::ViewShow, &[R], V),
    (IMAGE, "Decode", Op::ImageDecode, &[R, S], B),
    (IMAGE, "DecodeBytes", Op::ImageDecodeBytes, &[R, BS], B),
    (IMAGE, "SetPixelsOf", Op::ImagePixels, &[R, IS, I, I], B),
    ("Ferrite.Resource", "Read", Op::ResourceRead, &[S], BS),
    (IMAGE, "WidthOf", Op::ImageWidth, &[R], I),
    (IMAGE, "HeightOf", Op::ImageHeight, &[R], I),
    (IMAGE, "FramesOf", Op::ImageFrames, &[R], I),
    (IMAGE, "DelayOf", Op::ImageDelay, &[R, I], I),
    (IMAGE, "LoopsOf", Op::ImageLoops, &[R], I),
    (IMAGE, "FrameOf", Op::ImageFrame, &[R], I),
    (IMAGE, "ShowFrameOf", Op::ImageShowFrame, &[R, I], B),
    (SOUND, "Decode", Op::SoundDecode, &[R, S], B),
    (SOUND, "DecodeBytes", Op::SoundDecodeBytes, &[R, BS], B),
    (SOUND, "MakeTone", Op::SoundTone, &[R, I, I], V),
    (SOUND, "MillisOf", Op::SoundMillis, &[R], I),
    (SOUND, "PlayOf", Op::SoundPlay, &[R, F, B], I),
    (SOUND, "StopStream", Op::SoundStop, &[I], V),
    (SOUND, "StreamPlaying", Op::SoundPlaying, &[I], B),
    (VIBRATOR, "HasVibrator", Op::VibratorHas, &[], B),
    (VIBRATOR, "Run", Op::Vibrate, &[I], V),
    (HTTP, "Begin", Op::HttpBegin, &[R, S, S, S, BS, I], I),
    (HTTP, "StatusOf", Op::HttpStatus, &[I], I),
    (HTTP, "ErrorOf", Op::HttpError, &[I], S),
    (HTTP, "HeadersOf", Op::HttpHeaders, &[I], S),
    (HTTP, "BodyOf", Op::HttpBody, &[I], BS),
    (HTTP, "UrlOf", Op::HttpUrl, &[I], S),
    (HTTP, "End", Op::HttpEnd, &[I], V),
];

/// The permission intrinsic `id` (with `BIT`) needs: `Ferrite.System`'s
/// `apps`, changing a setting `settings`, an HTTP request `internet`.
pub fn permission(id: u32) -> u32 {
    match TABLE.get((id & !BIT) as usize) {
        Some((HTTP, _, Op::HttpBegin, ..)) => ferrite_format::permissions::INTERNET,
        Some((SYSTEM, ..)) => ferrite_format::permissions::APPS,
        // every app's notifications, the status bar's window: the status bar's
        Some((NOTIFICATIONS, _, Op::NotifyList | Op::NotifyOpen | Op::NotifyDismiss, ..) | (_, _, Op::BarExpand, ..)) => {
            ferrite_format::permissions::WINDOWS
        }
        Some((SETTINGS, _, Op::SettingSet, ..)) => ferrite_format::permissions::SETTINGS,
        Some((_, _, Op::PowerAsk, ..)) => ferrite_format::permissions::POWER,
        Some((PACKAGES, _, Op::PackageUninstall | Op::PackageClear | Op::PackageStop | Op::PackagePermission, ..)) => {
            ferrite_format::permissions::PACKAGES
        }
        _ => 0,
    }
}

/// A storage entry as `Ferrite.Storage` reads it: `d` or `f`, the size (an int's at most),
/// when it changed (seconds since 2000 UTC, `Ferrite.DateTime`'s; 0: not known), the name,
/// between tabs.
fn entry_line(e: &crate::FileEntry) -> String {
    // (1970 to 2000: 30 years, 7 of them leap)
    const Y2000: u64 = 946_684_800;
    let size = e.size.min(i32::MAX as u64);
    let at = e.modified.saturating_sub(Y2000).min(i32::MAX as u64);
    alloc::format!("{}\t{size}\t{at}\t{}", if e.dir { 'd' } else { 'f' }, e.name)
}

/// The intrinsic `class.method`, if `m` (static) has its signature: its id
/// (with `BIT`); `Some(Err(()))` for the right name but the wrong signature.
pub fn resolve(class: &str, method: &str, m: &MethodDef) -> Option<Result<u32, ()>> {
    let k = TABLE
        .iter()
        .position(|(c, n, ..)| *c == class && *n == method)?;
    let (.., params, ret) = TABLE[k];
    let same = |t: &TypeRef, w: &T| t.kind == w.0 && t.dims == w.1;
    let ok = m.params.len() == params.len()
        && m.params.iter().zip(params).all(|(t, w)| same(t, w))
        && same(&m.ret, &ret);
    Some(if ok { Ok(BIT | k as u32) } else { Err(()) })
}

fn ch(c: u32) -> char {
    char::from_u32(c).unwrap_or('\u{FFFD}')
}

/// Whether intrinsic `class.op` is the looper thread's alone: what records a frame, shows
/// it, or touches a view's node (measuring the screen and text is anyone's).
fn looper_only(class: &str, op: Op) -> bool {
    match class {
        VIEW => true,
        SCREEN => !matches!(
            op,
            Op::ScreenWidth | Op::ScreenHeight | Op::ScreenInset | Op::TextWidth | Op::TextAscent | Op::LineHeight
        ),
        _ => false,
    }
}

/// Whether intrinsic `class.op` is refused in an isolate: what the looper's thread alone may
/// do (an isolate has no window), HTTP and Binder (the process's: its calls come back to its
/// main VM).
fn not_in_isolate(class: &str, op: Op) -> bool {
    looper_only(class, op)
        || matches!(
            class,
            HTTP | "Ferrite.ServiceManager" | "Ferrite.BinderProxy" | "Ferrite.Binder"
        )
}

/// Char index of byte offset `b` in `s`.
fn char_index(s: &str, b: usize) -> u32 {
    s[..b].chars().count() as u32
}

impl Vm {
    /// Run intrinsic `id` (without `BIT`).
    pub(crate) fn intrinsic(&mut self, id: u32, args: &[u32]) -> Result<u32, Fault> {
        let (class, _, op, ..) = *TABLE.get(id as usize).ok_or(Fault::BadAccess)?;
        // (drawing and views are the looper's thread's, as Android's)
        if self.threads.cur != 0 && looper_only(class, op) {
            return Err(Fault::WrongThread);
        }
        if self.in_isolate() && not_in_isolate(class, op) {
            return Err(Fault::InIsolate);
        }
        let a = |i: usize| args[i];
        // what is recorded is in pixels: units times the density
        let d = self.density.clamp(1, 8) as i32;
        let df = d as f32;
        Ok(match op {
            Op::Substring => {
                let s = self.text(a(0))?;
                let (start, len) = (a(1) as i32, a(2) as i32);
                let n = s.chars().count() as i64;
                if start < 0 || len < 0 || start as i64 + len as i64 > n {
                    return Err(Fault::IndexOutOfRange);
                }
                let sub: String = s.chars().skip(start as usize).take(len as usize).collect();
                self.new_string(sub.as_bytes())?
            }
            Op::IndexOf | Op::LastIndexOf => {
                let (s, v) = (self.text(a(0))?, self.text(a(1))?);
                let at = if matches!(op, Op::IndexOf) {
                    s.find(v.as_str())
                } else {
                    s.rfind(v.as_str())
                };
                at.map_or(-1, |b| char_index(&s, b) as i32) as u32
            }
            Op::Contains | Op::StartsWith | Op::EndsWith => {
                let (s, v) = (self.text(a(0))?, self.text(a(1))?);
                (match op {
                    Op::Contains => s.contains(v.as_str()),
                    Op::StartsWith => s.starts_with(v.as_str()),
                    _ => s.ends_with(v.as_str()),
                }) as u32
            }
            Op::ToUpper | Op::ToLower | Op::Trim => {
                let s = self.text(a(0))?;
                let t = match op {
                    Op::ToUpper => s.to_uppercase(),
                    Op::ToLower => s.to_lowercase(),
                    _ => String::from(s.trim()),
                };
                if t == s {
                    a(0) // unchanged: the same (immutable) string
                } else {
                    self.new_string(t.as_bytes())?
                }
            }
            Op::Replace => {
                let (s, old, new) = (self.text(a(0))?, self.text(a(1))?, self.text(a(2))?);
                if old.is_empty() || !s.contains(old.as_str()) {
                    a(0)
                } else {
                    let t = s.replace(old.as_str(), &new);
                    self.new_string(t.as_bytes())?
                }
            }
            Op::Split => {
                let s = self.text(a(0))?;
                let parts: Vec<&str> = s.split(ch(a(1))).collect();
                self.new_strings(&parts)?
            }
            Op::CompareTo => {
                let (s, v) = (self.text(a(0))?, self.text(a(1))?);
                // UTF-8 byte order is code point order
                match s.as_bytes().cmp(v.as_bytes()) {
                    core::cmp::Ordering::Less => -1i32 as u32,
                    core::cmp::Ordering::Equal => 0,
                    core::cmp::Ordering::Greater => 1,
                }
            }
            Op::Join => {
                let sep = if a(0) == 0 {
                    String::new()
                } else {
                    self.text(a(0))?
                };
                let parts = self.array_words(a(1))?;
                let mut out = String::new();
                for (i, &h) in parts.iter().enumerate() {
                    if i > 0 {
                        out.push_str(&sep);
                    }
                    if h != 0 {
                        out.push_str(&self.text(h)?);
                    }
                }
                self.new_string(out.as_bytes())?
            }
            Op::FromChars => {
                let cs = self.array_words(a(0))?;
                let s: String = cs.iter().map(|&c| ch(c)).collect();
                self.new_string(s.as_bytes())?
            }
            Op::SqlOpen
            | Op::SqlClose
            | Op::SqlExec
            | Op::SqlError
            | Op::SqlChanges
            | Op::SqlLastRowId
            | Op::SqlAutocommit
            | Op::SqlPrepare
            | Op::SqlStep
            | Op::SqlReset
            | Op::SqlClear
            | Op::SqlFinalize
            | Op::SqlStmtError
            | Op::SqlBindInt
            | Op::SqlBindFloat
            | Op::SqlBindString
            | Op::SqlBindBlob
            | Op::SqlBindNull
            | Op::SqlParamCount
            | Op::SqlParamIndex
            | Op::SqlColCount
            | Op::SqlColName
            | Op::SqlColType
            | Op::SqlColFits
            | Op::SqlColInt
            | Op::SqlColFloat
            | Op::SqlColString
            | Op::SqlColBlob => return self.sql(op, args),
            Op::FromCharRange => {
                let n = self.array_len(a(0))?;
                let (start, len) = (a(1) as i32, a(2) as i32);
                if start < 0 || len < 0 || start as i64 + len as i64 > n as i64 {
                    return Err(Fault::IndexOutOfRange);
                }
                let w = self.heap.words(a(0)).ok_or(Fault::BadAccess)?;
                let s: String = w[start as usize..(start + len) as usize].iter().map(|&c| ch(c)).collect();
                self.new_string(s.as_bytes())?
            }
            Op::ToChars => {
                let s = self.text(a(0))?;
                let cs: Vec<u32> = s.chars().map(|c| c as u32).collect();
                let arr = self.alloc(builtin::ARRAY_PRIM, cs.len())?;
                for (i, c) in cs.into_iter().enumerate() {
                    self.heap.set(arr, i, c);
                }
                arr
            }
            Op::ResourceRead => {
                let name = self.text(a(0))?;
                match self.prog.resource(&name).cloned() {
                    Some(data) => self.new_bytes(&data)?,
                    None => 0,
                }
            }
            Op::FromUtf8 => {
                // invalid sequences as U+FFFD
                let b = self.bytes_of(a(0))?;
                self.new_string(&b)?
            }
            Op::ToUtf8 => {
                let s = self.text(a(0))?;
                self.new_bytes(s.as_bytes())?
            }
            Op::ParseInt => {
                let s = self.text(a(0))?;
                s.trim().parse::<i32>().map_err(|_| Fault::Format)? as u32
            }
            Op::ParseFloat => {
                let s = self.text(a(0))?;
                s.trim()
                    .parse::<f32>()
                    .map_err(|_| Fault::Format)?
                    .to_bits()
            }
            Op::FormatInt | Op::FormatFloat => {
                let n = if matches!(op, Op::FormatInt) {
                    Number::Int(a(0) as i32)
                } else {
                    Number::Float(f32::from_bits(a(0)))
                };
                let spec = self.text(a(1))?;
                let s = format_number(n, &spec).ok_or(Fault::Format)?;
                self.new_string(s.as_bytes())?
            }
            Op::IsDigit => ch(a(0)).is_ascii_digit() as u32,
            Op::IsLetter => ch(a(0)).is_alphabetic() as u32,
            Op::IsWhiteSpace => ch(a(0)).is_whitespace() as u32,
            Op::IsUpper => ch(a(0)).is_uppercase() as u32,
            Op::IsLower => ch(a(0)).is_lowercase() as u32,
            Op::CharToUpper | Op::CharToLower => {
                let c = ch(a(0));
                let mut m: Vec<char> = if matches!(op, Op::CharToUpper) {
                    c.to_uppercase().collect()
                } else {
                    c.to_lowercase().collect()
                };
                // one char only (`ß` stays `ß`)
                if m.len() == 1 {
                    m.pop().unwrap() as u32
                } else {
                    a(0)
                }
            }
            Op::ThreadStart => self.thread_start(a(0), a(1) != 0)?,
            Op::ThreadSleep => self.thread_sleep(a(0) as i32)?,
            Op::ThreadYield => self.thread_sleep(0)?,
            Op::ThreadJoin => self.thread_join(a(0), a(1) as i32)?,
            Op::ThreadAlive => self.thread_alive(a(0)),
            Op::ThreadCurrent => self.threads.current_id(),
            Op::LockEnter => self.lock_enter(a(0), a(1) != 0)?,
            Op::LockExit => self.lock_exit(a(0))?,
            Op::LockHeld => self.lock_held(a(0))?,
            Op::LockWait => self.lock_wait(a(0), a(1) as i32)?,
            Op::LockPulse => self.lock_pulse(a(0), a(1) != 0)?,
            Op::Post => {
                self.post(a(0), 0)?;
                0
            }
            Op::PostDelayed => {
                let ms = (a(0) as i32).max(0) as u64;
                self.post(a(1), ms * 1000)?;
                0
            }
            Op::PostFrame => {
                self.post_frame(a(0))?;
                0
            }
            Op::PostMicrotask => {
                self.post_micro(a(0))?;
                0
            }
            Op::Resume => {
                self.schedule_resume(a(0))?;
                0
            }
            Op::Quit => {
                self.quit();
                0
            }
            Op::SetHandler => {
                self.set_handler(a(0))?;
                0
            }
            // (wraps after 49 days: differences stay right)
            Op::Millis => (self.time_now() / 1000) as u32,
            Op::InputTime => (self.event.unwrap_or_else(|| self.time_now()) / 1000) as u32,
            Op::Exp => libm::expf(f32::from_bits(a(0))).to_bits(),
            Op::Sqrt => libm::sqrtf(f32::from_bits(a(0))).to_bits(),
            Op::Sin => libm::sinf(f32::from_bits(a(0))).to_bits(),
            Op::Cos => libm::cosf(f32::from_bits(a(0))).to_bits(),
            Op::ProcessId => self.pid,
            Op::ServiceAdd => {
                let name = self.text(a(0))?;
                self.service_add(&name, a(1))?
            }
            Op::ServiceGet => {
                let name = self.text(a(0))?;
                self.service_get(&name)?
            }
            Op::Transact => self.transact(args)?,
            Op::CopyBytes => {
                let (from, to) = (a(0), a(2));
                let span = |h: u32, at: u32, n: u32| -> Result<usize, Fault> {
                    let len = self.byte_len_checked(h)?;
                    let (at, n) = (at as i32, n as i32);
                    if at < 0 || n < 0 || at as usize + n as usize > len {
                        return Err(Fault::IndexOutOfRange);
                    }
                    Ok(4 + at as usize)
                };
                let (fa, ta, n) = (span(from, a(1), a(4))?, span(to, a(3), a(4))?, a(4) as usize);
                if from == to {
                    let tmp = self.heap.slot_bytes(from).ok_or(Fault::BadAccess)?[fa..fa + n].to_vec();
                    let w = self.heap.words_mut(to).ok_or(Fault::BadAccess)?;
                    for (k, b) in tmp.into_iter().enumerate() {
                        let (i, sh) = ((ta + k) / 4, (ta + k) % 4 * 8);
                        w[i] = w[i] & !(0xff << sh) | u32::from(b) << sh;
                    }
                } else if !self.heap.copy_bytes(from, fa, to, ta, n) {
                    return Err(Fault::BadAccess);
                }
                0
            }
            Op::ReplyBytes => self.reply_bytes()?,
            Op::ReplyRefs => self.reply_refs()?,
            Op::ReplyError => self.reply_error()?,
            Op::ReplyWith => self.reply_with(args)?,
            Op::CallingPid => self.calling_pid(),
            Op::ProxyAlive => self.proxy_alive(a(0))?,
            Op::ProxyLink => self.proxy_link(a(0), a(1))?,
            Op::ProxyUnlink => self.proxy_unlink(a(0), a(1))?,
            Op::ScreenWidth => self.screen.0,
            Op::ScreenHeight => self.screen.1,
            Op::ScreenInset => self.insets[(a(0) & 3) as usize],
            Op::ScreenClear => {
                self.drawing()?.clear(a(0));
                0
            }
            Op::FillRect => {
                let i = |k: usize| (a(k) as i32).saturating_mul(d);
                self.drawing()?.fill_rect(i(0), i(1), i(2), i(3), a(4));
                0
            }
            Op::SetPaint => {
                use ferrite_gfx::{Cap, Join, Paint, Style};
                let style = match a(1) {
                    1 => Style::Stroke,
                    2 => Style::FillAndStroke,
                    _ => Style::Fill,
                };
                let cap = match a(3) {
                    1 => Cap::Round,
                    2 => Cap::Square,
                    _ => Cap::Butt,
                };
                let join = match a(4) {
                    1 => Join::Round,
                    2 => Join::Bevel,
                    _ => Join::Miter,
                };
                let width = f32::from_bits(a(2)) * df;
                let p = Paint {
                    color: a(0),
                    style,
                    width: if width.is_finite() {
                        width.max(0.0)
                    } else {
                        0.0
                    },
                    cap,
                    join,
                };
                self.drawing()?.set_paint(&p);
                0
            }
            Op::SetGradient => {
                let f = |k: usize| f32::from_bits(a(k)) * df;
                if a(4) == 0 {
                    return Err(Fault::NullReference);
                }
                let colors = self.array_words(a(4))?;
                let positions = match a(5) {
                    0 => None,
                    h => Some(self.array_words(h)?),
                };
                let n = colors.len();
                let stops: Vec<(u32, f32)> = colors
                    .iter()
                    .enumerate()
                    .map(|(i, &c)| {
                        let p = match &positions {
                            Some(ps) => ps.get(i).map_or(1.0, |&p| f32::from_bits(p)),
                            // evenly spread
                            None if n > 1 => i as f32 / (n - 1) as f32,
                            None => 0.0,
                        };
                        (c, p)
                    })
                    .collect();
                self.drawing()?
                    .set_gradient(Some((f(0), f(1), f(2), f(3), &stops)));
                0
            }
            Op::ClearGradient => {
                self.drawing()?.set_gradient(None);
                0
            }
            Op::ShapeRect | Op::ShapeOval | Op::ShapeLine | Op::ClipRect => {
                let f = |k: usize| f32::from_bits(a(k)) * df;
                let l = self.drawing()?;
                let (x0, y0, x1, y1) = (f(0), f(1), f(2), f(3));
                match op {
                    Op::ShapeRect => l.rect(x0, y0, x1, y1),
                    Op::ShapeOval => l.oval(x0, y0, x1, y1),
                    Op::ShapeLine => l.line(x0, y0, x1, y1),
                    _ => l.clip_rect(x0, y0, x1, y1),
                }
                0
            }
            Op::ShapeRoundRect => {
                let f = |k: usize| f32::from_bits(a(k)) * df;
                self.drawing()?
                    .round_rect(f(0), f(1), f(2), f(3), f(4), f(5));
                0
            }
            Op::ShapeArc => {
                let f = |k: usize| f32::from_bits(a(k));
                let g = |k: usize| f(k) * df;
                self.drawing()?
                    .arc(g(0), g(1), g(2), g(3), f(4), f(5), a(6) != 0);
                0
            }
            Op::PathData | Op::ClipPathData => {
                if a(0) == 0 || a(2) == 0 {
                    return Err(Fault::NullReference);
                }
                let mut verbs = self.array_words(a(0))?;
                verbs.truncate(a(1) as usize);
                let mut pts = self.array_words(a(2))?;
                pts.truncate(a(3) as usize);
                let pts: Vec<f32> = pts.into_iter().map(|p| f32::from_bits(p) * df).collect();
                match op {
                    Op::PathData => self.drawing()?.path(a(4) == 1, &verbs, &pts),
                    _ => self.drawing()?.clip_path(a(4) == 1, &verbs, &pts),
                }
                0
            }
            Op::Save => {
                self.drawing()?.save();
                0
            }
            Op::Translate | Op::Scale => {
                let (x, y) = (f32::from_bits(a(0)), f32::from_bits(a(1)));
                let l = self.drawing()?;
                match op {
                    // (a scale or a turn is the same in units and pixels)
                    Op::Translate => l.translate(x * df, y * df),
                    _ => l.scale(x, y),
                }
                0
            }
            Op::Rotate => {
                self.drawing()?.rotate(f32::from_bits(a(0)));
                0
            }
            Op::Restore => {
                self.drawing()?.restore();
                0
            }
            Op::ScreenShow => {
                self.show();
                0
            }
            Op::DrawText => {
                let t = self.text_or_empty(a(2))?;
                let i = |k: usize| (a(k) as i32).saturating_mul(d);
                self.drawing()?.text(i(0), i(1), i(3), a(4), &t);
                0
            }
            Op::TextWidth => {
                let t = self.text_or_empty(a(0))?;
                // (in pixels at the size it is drawn, whole units: it fits)
                let w = ferrite_text::with(|e| e.width(&t, (a(1) as i32).saturating_mul(d)));
                (w.max(0) as u32).div_ceil(d as u32)
            }
            Op::TextAscent | Op::LineHeight => {
                let m = ferrite_text::with(|e| e.metrics((a(0) as i32).saturating_mul(d)));
                let v = if matches!(op, Op::TextAscent) { m.ascent } else { m.line_height };
                ((v + d / 2) / d) as u32
            }
            Op::ImageDecode | Op::ImageDecodeBytes => {
                if a(0) == 0 {
                    return Err(Fault::NullReference);
                }
                type Decoded = (Option<ferrite_gfx::Image>, Option<ferrite_image::Gif>, Option<u64>);
                // (run again, its work done on the host's thread: its outcome)
                let (r, gif, ticks) = match self.job_result::<Decoded>() {
                    Some(r) => r?,
                    None => {
                        let data = if matches!(op, Op::ImageDecode) {
                            let name = self.text(a(1))?;
                            let Some(data) = self.prog.resource(&name).cloned() else {
                                return Ok(0);
                            };
                            data
                        } else {
                            alloc::sync::Arc::from(self.bytes_of(a(1))?)
                        };
                        let clock = self.clock;
                        self.run_off(data.len() >= crate::offload::WORTH, move || -> Decoded {
                            let t = clock.map(|c| c());
                            // a GIF: its first frame, the rest kept to be asked for
                            // (one frame only: nothing kept)
                            let mut gif = None;
                            let r = if ferrite_image::is_gif(&data) {
                                ferrite_image::Gif::new(data.clone()).map(|mut g| {
                                    let img = g.frame(0);
                                    gif = (g.frames() > 1).then_some(g);
                                    img
                                })
                            } else {
                                ferrite_image::decode(&data)
                            };
                            let ticks = clock.zip(t).map(|(c, t)| c().wrapping_sub(t) as u64);
                            (r.ok(), gif, ticks)
                        })?
                    }
                };
                if let (Some(ticks), Some(img)) = (ticks, &r) {
                    self.decoded += 1;
                    self.decode_ticks += ticks;
                    self.last_decode = (img.width(), img.height(), ticks);
                }
                match r {
                    Some(img) => {
                        self.images.insert(a(0), alloc::sync::Arc::new(img));
                        if let Some(g) = gif {
                            self.gifs.insert(a(0), (g, 0));
                        }
                        1
                    }
                    None => 0,
                }
            }
            Op::SoundDecode | Op::SoundDecodeBytes | Op::SoundTone | Op::SoundMillis | Op::SoundPlay
                if a(0) == 0 =>
            {
                return Err(Fault::NullReference);
            }
            Op::SoundDecode | Op::SoundDecodeBytes => {
                let data = if matches!(op, Op::SoundDecode) {
                    let name = self.text(a(1))?;
                    let Some(data) = self.prog.resource(&name).cloned() else {
                        return Ok(0);
                    };
                    data
                } else {
                    alloc::sync::Arc::from(self.bytes_of(a(1))?)
                };
                match ferrite_audio::decode_wav(&data) {
                    Ok(pcm) => {
                        self.sound_loaded(a(0), pcm);
                        1
                    }
                    Err(_) => 0,
                }
            }
            Op::SoundTone => {
                let pcm = ferrite_audio::tone((a(1) as i32).max(0) as u32, (a(2) as i32).max(0) as u32);
                self.sound_loaded(a(0), pcm);
                0
            }
            Op::SoundMillis => self.sounds.get(&a(0)).map_or(0, |s| s.millis),
            Op::HttpBegin => {
                let method = self.text(a(1))?;
                let url = self.text(a(2))?;
                let headers = if a(3) == 0 { String::new() } else { self.text(a(3))? };
                let body = if a(4) == 0 { Vec::new() } else { self.bytes_of(a(4))? };
                let timeout = (a(5) as i32).max(0) as u32;
                // the URL checked here: its error the call's at once
                let request = ferrite_net::url::Url::parse(&url).map(|_| ferrite_net::Request {
                    method: method.to_ascii_uppercase(),
                    url,
                    headers: ferrite_net::headers_from_text(&headers),
                    body,
                    timeout_ms: timeout,
                });
                self.http_begin(a(0), request)?
            }
            Op::HttpStatus => match self.http_outcome(a(0)) {
                Some(Ok(r)) => u32::from(r.status),
                _ => 0,
            },
            Op::HttpError | Op::HttpHeaders | Op::HttpUrl => {
                let text = match (op, self.http_outcome(a(0))) {
                    (Op::HttpError, Some(Err(e))) => Some(e.clone()),
                    (Op::HttpHeaders, Some(Ok(r))) => Some(ferrite_net::headers_to_text(&r.headers)),
                    (Op::HttpUrl, Some(Ok(r))) => Some(r.url.clone()),
                    _ => None,
                };
                match text {
                    Some(t) => self.new_string(t.as_bytes())?,
                    None => 0,
                }
            }
            Op::HttpBody => {
                // taken once: the call keeps it as a byte[]
                let body = match self.http.iter_mut().find(|c| c.id == a(0)) {
                    Some(crate::HttpCall {
                        outcome: Some(Ok(r)), ..
                    }) => core::mem::take(&mut r.body),
                    _ => return Ok(0),
                };
                self.new_bytes(&body)?
            }
            Op::HttpEnd => {
                self.http_end(a(0));
                0
            }
            Op::SoundPlay => {
                let volume = f32::from_bits(a(1));
                match (self.system, self.sounds.get(&a(0))) {
                    (Some(s), Some(sound)) if sound.id != 0 => s.sound_play(self.pid, sound.id, volume, a(2) != 0),
                    _ => 0,
                }
            }
            Op::SoundStop => {
                if let Some(s) = self.system {
                    s.sound_stop(self.pid, a(0));
                }
                0
            }
            Op::SoundPlaying => self.system.is_some_and(|s| s.sound_playing(a(0))) as u32,
            Op::VibratorHas => self.system.is_some_and(|s| s.has_vibrator()) as u32,
            Op::Vibrate => {
                // (at most 5 s, as Android's timed output caps it)
                let ms = (a(0) as i32).clamp(0, 5000) as u32;
                if let Some(s) = self.system {
                    s.vibrate(self.pid, ms);
                }
                0
            }
            Op::ImagePixels => {
                if a(0) == 0 || a(1) == 0 {
                    return Err(Fault::NullReference);
                }
                let (w, h) = (a(2) as i32, a(3) as i32);
                let n = self.array_len(a(1))?;
                // (as large as a decoded one may be: the decoders' limit)
                let fits = w > 0 && h > 0 && w <= IMAGE_SIDE && h <= IMAGE_SIDE;
                if !fits || n != w as usize * h as usize {
                    return Ok(0);
                }
                let px = self.heap.words(a(1)).ok_or(Fault::BadAccess)?.to_vec();
                let img = ferrite_gfx::Image::new(w as u32, h as u32, px);
                // (a new picture: a frame drawing it sends its pixels again;
                // an animation's frames no longer)
                self.images.insert(a(0), alloc::sync::Arc::new(img));
                self.gifs.remove(&a(0));
                1
            }
            Op::ImageFrames | Op::ImageDelay | Op::ImageLoops | Op::ImageFrame | Op::ImageShowFrame
                if a(0) == 0 =>
            {
                return Err(Fault::NullReference);
            }
            Op::ImageFrames => match self.gifs.get(&a(0)) {
                Some((g, _)) => g.frames() as u32,
                None => self.images.contains_key(&a(0)) as u32,
            },
            Op::ImageDelay => {
                let i = a(1) as i32;
                match self.gifs.get(&a(0)) {
                    Some((g, _)) if i >= 0 => g.delay(i as usize),
                    _ => 0,
                }
            }
            Op::ImageLoops => self.gifs.get(&a(0)).map_or(0, |(g, _)| g.loops()),
            Op::ImageFrame => self.gifs.get(&a(0)).map_or(0, |&(_, at)| at),
            Op::ImageShowFrame => {
                let i = a(1) as i32;
                let Some((g, at)) = self.gifs.get_mut(&a(0)) else {
                    return Ok((i == 0 && self.images.contains_key(&a(0))) as u32);
                };
                if i < 0 || i as usize >= g.frames() {
                    return Ok(0);
                }
                if *at != i as u32 {
                    // (a new picture: a frame drawing it sends its pixels)
                    let img = g.frame(i as usize);
                    *at = i as u32;
                    self.images.insert(a(0), alloc::sync::Arc::new(img));
                }
                1
            }
            Op::ImageWidth | Op::ImageHeight => {
                if a(0) == 0 {
                    return Err(Fault::NullReference);
                }
                self.images.get(&a(0)).map_or(0, |i| match op {
                    Op::ImageWidth => i.width(),
                    _ => i.height(),
                })
            }
            Op::ViewRecord
            | Op::ViewPlace
            | Op::ViewTransform
            | Op::ViewLayer
            | Op::ViewDraw
            | Op::ViewShow
                if a(0) == 0 =>
            {
                return Err(Fault::NullReference);
            }
            Op::ViewTransform => {
                use ferrite_gfx::Matrix;
                // (a number that isn't one: as if not given)
                let f = |k: usize, or: f32| {
                    let v = f32::from_bits(a(k));
                    if v.is_finite() { v } else { or }
                };
                let (tx, ty) = (f(1, 0.0) * df, f(2, 0.0) * df);
                let (sx, sy, turn) = (f(3, 1.0), f(4, 1.0), f(5, 0.0));
                let (px, py) = (f(6, 0.0) * df, f(7, 0.0) * df);
                let matrix = if (sx, sy, turn) == (1.0, 1.0, 0.0) {
                    // only moved: by whole pixels, so what it draws is
                    // what it drew (kept shapes, text and images as they
                    // are)
                    Matrix::translate(libm::floorf(tx + 0.5), libm::floorf(ty + 0.5))
                } else {
                    // scaled, then turned, about the pivot; then moved
                    Matrix::translate(tx + px, ty + py)
                        .concat(&Matrix::rotate(turn))
                        .concat(&Matrix::scale(sx, sy))
                        .concat(&Matrix::translate(-px, -py))
                };
                let alpha = libm::floorf(f(8, 1.0).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                let n = self.node(a(0));
                (n.matrix, n.alpha) = (matrix, alpha);
                0
            }
            Op::ViewLayer => {
                self.node(a(0)).layer = a(1) != 0;
                0
            }
            Op::ViewRecord => {
                self.record(a(0))?;
                0
            }
            Op::ViewRecorded => {
                self.recorded();
                0
            }
            Op::ViewPlace => {
                let i = |k: usize| (a(k) as i32).saturating_mul(d);
                let n = self.node(a(0));
                (n.x, n.y, n.width, n.height, n.clip) = (i(1), i(2), i(3), i(4), a(5) != 0);
                0
            }
            Op::ViewDraw => {
                self.drawing()?.node(a(0));
                0
            }
            Op::ViewShow => {
                self.show_view(a(0));
                0
            }
            Op::DrawImage | Op::DrawImageScaled => {
                if a(0) == 0 {
                    return Err(Fault::NullReference);
                }
                // an Image that holds nothing draws nothing
                if let Some(img) = self.images.get(&a(0)).cloned() {
                    // (its pixels are units: an image is as big as on a
                    // screen of density 1)
                    let i = |k: usize| (a(k) as i32).saturating_mul(d);
                    let (w, h) = match op {
                        Op::DrawImage => (img.width() as i32 * d, img.height() as i32 * d),
                        _ => (i(3), i(4)),
                    };
                    self.drawing()?.image(&img, i(1), i(2), w, h);
                }
                0
            }
            Op::PackageIds => {
                let ids = self.system.map(|s| s.packages()).unwrap_or_default();
                let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
                self.new_strings(&ids)?
            }
            Op::PackageDescribe => {
                let id = self.text(a(0))?;
                match self.system.and_then(|s| s.package(&id)) {
                    Some(p) => {
                        let text = self.describe(&p);
                        self.new_string(text.as_bytes())?
                    }
                    None => 0,
                }
            }
            // (not its own: an app doesn't remove or stop itself)
            Op::PackageUninstall => {
                let id = self.text(a(0))?;
                let r = match self.system {
                    _ if self.app_id().as_deref() == Some(id.as_str()) => {
                        Err(String::from("an app can't remove itself"))
                    }
                    Some(s) => s.uninstall(&id),
                    None => Err(String::from("no system")),
                };
                match r {
                    Ok(()) => 0,
                    Err(why) => self.new_string(why.as_bytes())?,
                }
            }
            Op::PackageClear => {
                let id = self.text(a(0))?;
                let known = self.system.and_then(|s| s.package(&id)).is_some();
                match self.files {
                    Some(f) if known && self.app_id().as_deref() != Some(id.as_str()) => {
                        let names = f.list(&id);
                        names.iter().all(|n| f.delete(&id, n)) as u32
                    }
                    _ => 0,
                }
            }
            Op::PackageStop => {
                let id = self.text(a(0))?;
                match self.system {
                    Some(s) if self.app_id().as_deref() != Some(id.as_str()) => s.stop(&id),
                    _ => 0,
                }
            }
            // (nor allows itself anything)
            Op::PackagePermission => {
                let (id, name) = (self.text(a(0))?, self.text(a(1))?);
                match (self.system, ferrite_format::permissions::by_name(&name)) {
                    (Some(s), Some(bit)) if self.app_id().as_deref() != Some(id.as_str()) => {
                        s.set_permission(&id, bit, a(2) != 0) as u32
                    }
                    _ => 0,
                }
            }
            Op::SystemStart => {
                let id = self.text(a(0))?;
                let pid = self.system.and_then(|s| s.start(&id));
                pid.map_or(-1, |p| p as i32) as u32
            }
            Op::SystemFront => self.system.is_some_and(|s| s.front(a(0))) as u32,
            Op::ScreenToBack => self.system.is_some_and(|s| s.to_back(self.pid)) as u32,
            Op::SystemHome => {
                if let Some(s) = self.system {
                    s.home();
                }
                0
            }
            Op::SystemRecents => {
                if let Some(s) = self.system {
                    s.recents();
                }
                0
            }
            // the wall clock: seconds since 2000 UTC (an int lasts till
            // 2068), the ms into the second
            Op::ExceptionTrace => {
                let words = match a(0) {
                    0 => Vec::new(),
                    h if self.heap.class_of(h) == Some(crate::builtin::ARRAY_PRIM) => {
                        self.heap.words(h).ok_or(Fault::BadAccess)?.to_vec()
                    }
                    _ => return Err(Fault::BadAccess),
                };
                let text = self.trace_text(&words);
                self.new_string(text.as_bytes())?
            }
            Op::ClockSeconds => self.wall_us().div_euclid(1_000_000).clamp(0, i32::MAX as i64) as u32,
            Op::ClockFraction => self.wall_us().div_euclid(1000).rem_euclid(1000) as u32,
            Op::DeviceInfo => {
                let key = self.text(a(0))?;
                match self.system.and_then(|s| s.info(&key)) {
                    Some(v) => self.new_string(v.as_bytes())?,
                    None => 0,
                }
            }
            Op::SettingGet => {
                let key = self.text(a(0))?;
                match self.system.and_then(|s| s.setting(&key)) {
                    Some(v) => self.new_string(v.as_bytes())?,
                    None => 0,
                }
            }
            // the system's clipboard, else the process's own
            Op::ClipGet => {
                let clip = match self.system.and_then(|s| s.clipboard()) {
                    Some(t) => Some(t),
                    None => self.clip.clone(),
                };
                match clip {
                    Some(t) => self.new_string(t.as_bytes())?,
                    None => 0,
                }
            }
            Op::ClipSet => {
                let text = self.text(a(0))?;
                // too long: cut where a character starts
                let mut end = text.len().min(crate::CLIP_MAX);
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                let text = &text[..end];
                if !self.system.is_some_and(|s| s.set_clipboard(text)) {
                    self.clip = Some(text.into());
                }
                0
            }
            // (without the permission `notifications` an app's aren't shown: Android's)
            Op::NotifyPost => {
                use ferrite_abi::msg::{NOTIFICATION_TEXT_MAX, NOTIFICATION_TITLE_MAX};
                let (title, text) = (self.text(a(1))?, self.text(a(2))?);
                let (title, text) = (crate::notify::cut(&title, NOTIFICATION_TITLE_MAX), crate::notify::cut(&text, NOTIFICATION_TEXT_MAX));
                let may = self.prog.permissions & ferrite_format::permissions::NOTIFICATIONS != 0;
                (may && self.system.is_some_and(|s| s.notify(self.pid, a(0) as i32, &title, &text))) as u32
            }
            Op::NotifyCancel => {
                if let Some(s) = self.system {
                    s.cancel_notification(self.pid, (a(1) == 0).then_some(a(0) as i32));
                }
                0
            }
            // each one's app, id, title, text, when (seconds since 2000 UTC)
            Op::NotifyList => {
                let all = self.system.map(|s| s.notifications()).unwrap_or_default();
                let parts: Vec<String> = all
                    .iter()
                    .flat_map(|n| [n.app.clone(), alloc::format!("{}", n.id), n.title.clone(), n.text.clone(), alloc::format!("{}", n.when)])
                    .collect();
                let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
                self.new_strings(&parts)?
            }
            Op::NotifyOpen => {
                let app = self.text(a(0))?;
                self.system.is_some_and(|s| s.open_notification(&app, a(1) as i32)) as u32
            }
            Op::NotifyDismiss => {
                let app = self.text(a(0))?;
                if let Some(s) = self.system {
                    s.dismiss_notification(&app, a(1) as i32);
                }
                0
            }
            Op::BarExpand => self.system.is_some_and(|s| s.expand_bar(self.pid, (a(0) as i32).max(0) as u32)) as u32,
            Op::PowerAsk => self.system.is_some_and(|s| s.power(self.pid, a(0) != 0)) as u32,
            Op::SettingSet => {
                let (key, value) = (self.text(a(0))?, self.text(a(1))?);
                self.system.is_some_and(|s| s.set_setting(&key, &value)) as u32
            }
            Op::FileRead => {
                let name = self.text(a(0))?;
                let data = match self.app_id() {
                    Some(app) if crate::file_name_ok(&name) => {
                        self.files_off(move |f| f.read(&app, &name))?.flatten()
                    }
                    _ => None,
                };
                match data {
                    Some(d) if d.len() <= crate::FILE_MAX => self.new_bytes(&d)?,
                    _ => 0,
                }
            }
            Op::FileWrite => {
                let name = self.text(a(0))?;
                let data = self.bytes_of(a(1))?;
                match self.app_id() {
                    Some(app) if crate::file_name_ok(&name) && data.len() <= crate::FILE_MAX => {
                        self.files_off(move |f| f.write(&app, &name, &data))?.unwrap_or(false) as u32
                    }
                    _ => 0,
                }
            }
            Op::FileDelete => {
                let name = self.text(a(0))?;
                match self.app_id() {
                    Some(app) if crate::file_name_ok(&name) => {
                        self.files_off(move |f| f.delete(&app, &name))?.unwrap_or(false) as u32
                    }
                    _ => 0,
                }
            }
            Op::FileSize => {
                let name = self.text(a(0))?;
                let size = match (self.files, self.app_id()) {
                    (Some(f), Some(app)) if crate::file_name_ok(&name) => f.size(&app, &name),
                    _ => None,
                };
                // (none: -1; past an int: its largest)
                size.map_or(-1, |n| n.min(i32::MAX as u64) as i32) as u32
            }
            Op::FileReadAt => {
                let name = self.text(a(0))?;
                let (at, len) = (a(1) as i32, a(2) as i32);
                if at < 0 || len < 0 {
                    return Err(Fault::IndexOutOfRange);
                }
                let len = (len as usize).min(crate::FILE_MAX);
                let data = match self.app_id() {
                    Some(app) if crate::file_name_ok(&name) => {
                        self.files_off(move |f| f.read_at(&app, &name, at as u64, len))?.flatten()
                    }
                    _ => None,
                };
                match data {
                    Some(d) if d.len() <= len => self.new_bytes(&d)?,
                    _ => 0,
                }
            }
            Op::FileWriteAt => {
                // (name, offset, data, its start, its count)
                let name = self.text(a(0))?;
                let at = a(1) as i32;
                let data = self.bytes_of(a(2))?;
                let (start, count) = (a(3) as i32, a(4) as i32);
                if at < 0 || start < 0 || count < 0 || start as i64 + count as i64 > data.len() as i64 {
                    return Err(Fault::IndexOutOfRange);
                }
                let part = data[start as usize..(start + count) as usize].to_vec();
                let end = at as u64 + part.len() as u64;
                match self.app_id() {
                    Some(app)
                        if crate::file_name_ok(&name) && part.len() <= crate::FILE_MAX && end <= crate::FILE_SIZE_MAX =>
                    {
                        let work = move |f: &dyn crate::Files| f.write_at(&app, &name, at as u64, &part) && f.sync(&app, &name);
                        self.files_off(work)?.unwrap_or(false) as u32
                    }
                    _ => 0,
                }
            }
            Op::FileSetLength => {
                let name = self.text(a(0))?;
                let len = a(1) as i32;
                if len < 0 {
                    return Err(Fault::IndexOutOfRange);
                }
                match self.app_id() {
                    Some(app) if crate::file_name_ok(&name) => {
                        let work = move |f: &dyn crate::Files| f.set_len(&app, &name, len as u64) && f.sync(&app, &name);
                        self.files_off(work)?.unwrap_or(false) as u32
                    }
                    _ => 0,
                }
            }
            // the storage (`crate::storage`): what the path names, if the app may reach it
            Op::StorageAccess => {
                let path = self.text(a(0))?;
                match crate::storage::place(&path) {
                    None => 1,
                    Some(crate::storage::Place::In(v, _)) if !self.may_reach(&v) => {
                        if v.is_empty() { 2 } else { 3 }
                    }
                    Some(_) => 0,
                }
            }
            Op::StorageList => {
                use crate::storage::{FERRITE, DATA, Place};
                let path = self.text(a(0))?;
                let dir = |name: &str| crate::FileEntry { name: name.into(), dir: true, ..Default::default() };
                let found = match (crate::storage::place(&path), self.files) {
                    (Some(Place::Root), f) => {
                        // the shared volume's, Android's folder its own
                        let mut v = match f {
                            Some(f) if self.may_reach("") => f.entries("", "").unwrap_or_default(),
                            _ => Vec::new(),
                        };
                        v.retain(|e| !e.name.eq_ignore_ascii_case(FERRITE));
                        v.push(dir(FERRITE));
                        Some(v)
                    }
                    (Some(Place::Ferrite), _) => Some(alloc::vec![dir(DATA)]),
                    (Some(Place::Apps), f) => {
                        let ids = match (f, self.app_id()) {
                            (Some(f), Some(own)) if self.prog.permissions & ferrite_format::permissions::ALL_FILES != 0 => {
                                let mut ids = f.apps();
                                if !ids.contains(&own) {
                                    ids.push(own);
                                }
                                ids
                            }
                            (_, Some(own)) => alloc::vec![own],
                            _ => Vec::new(),
                        };
                        Some(ids.iter().filter(|id| crate::storage::volume_ok(id)).map(|id| {
                            let modified = f.and_then(|f| f.entry(id, "")).map_or(0, |e| e.modified);
                            crate::FileEntry { modified, ..dir(id) }
                        }).collect())
                    }
                    (Some(Place::In(v, r)), Some(f)) if self.may_reach(&v) => f.entries(&v, &r),
                    _ => None,
                };
                match found {
                    Some(mut v) => {
                        v.retain(|e| crate::storage::part_ok(&e.name));
                        v.sort_by(|x, y| x.name.cmp(&y.name));
                        let lines: Vec<String> = v.iter().map(entry_line).collect();
                        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
                        self.new_strings(&refs)?
                    }
                    None => 0,
                }
            }
            Op::StorageInfo => {
                use crate::storage::Place;
                let path = self.text(a(0))?;
                let name = path.rsplit('/').find(|p| !p.is_empty()).unwrap_or("");
                let dir = crate::FileEntry { name: name.into(), dir: true, ..Default::default() };
                let found = match (crate::storage::place(&path), self.files) {
                    (Some(Place::Root | Place::Ferrite | Place::Apps), _) => Some(dir),
                    (Some(Place::In(v, r)), Some(f)) if self.may_reach(&v) => {
                        match f.entry(&v, &r) {
                            Some(e) => Some(crate::FileEntry { name: name.into(), ..e }),
                            // an app's top: there, though it has no files yet
                            None if r.is_empty() && !v.is_empty() => Some(dir),
                            None => None,
                        }
                    }
                    _ => None,
                };
                match found {
                    Some(e) => self.new_string(entry_line(&e).as_bytes())?,
                    None => 0,
                }
            }
            Op::StorageRead => {
                let path = self.text(a(0))?;
                let (at, len) = (a(1) as i32, a(2) as i32);
                if at < 0 || len < 0 {
                    return Err(Fault::IndexOutOfRange);
                }
                let len = (len as usize).min(crate::FILE_MAX);
                let data = match self.storage_file(&path) {
                    Some((v, r)) => self.files_off(move |f| f.read_in(&v, &r, at as u64, len))?.flatten(),
                    _ => None,
                };
                match data {
                    Some(d) if d.len() <= len => self.new_bytes(&d)?,
                    _ => 0,
                }
            }
            Op::StorageWrite => {
                // (path, offset, data, its start, its count)
                let path = self.text(a(0))?;
                let at = a(1) as i32;
                let data = self.bytes_of(a(2))?;
                let (start, count) = (a(3) as i32, a(4) as i32);
                if at < 0 || start < 0 || count < 0 || start as i64 + count as i64 > data.len() as i64 {
                    return Err(Fault::IndexOutOfRange);
                }
                let part = data[start as usize..(start + count) as usize].to_vec();
                let end = at as u64 + part.len() as u64;
                match self.storage_file(&path) {
                    Some((v, r)) if part.len() <= crate::FILE_MAX && end <= crate::FILE_SIZE_MAX => {
                        let work = move |f: &dyn crate::Files| f.write_in(&v, &r, at as u64, &part) && f.sync_in(&v, &r);
                        self.files_off(work)?.unwrap_or(false) as u32
                    }
                    _ => 0,
                }
            }
            Op::StorageSetLength => {
                let path = self.text(a(0))?;
                let len = a(1) as i32;
                if len < 0 {
                    return Err(Fault::IndexOutOfRange);
                }
                match self.storage_file(&path) {
                    Some((v, r)) => {
                        let work = move |f: &dyn crate::Files| f.set_len_in(&v, &r, len as u64) && f.sync_in(&v, &r);
                        self.files_off(work)?.unwrap_or(false) as u32
                    }
                    _ => 0,
                }
            }
            Op::StorageMakeDir => {
                let path = self.text(a(0))?;
                match self.storage_file(&path) {
                    Some((v, r)) => self.files_off(move |f| f.make_dir(&v, &r))?.unwrap_or(false) as u32,
                    _ => 0,
                }
            }
            Op::StorageDelete => {
                let path = self.text(a(0))?;
                match self.storage_file(&path) {
                    Some((v, r)) => self.files_off(move |f| f.remove(&v, &r))?.unwrap_or(false) as u32,
                    _ => 0,
                }
            }
            Op::StorageMove => {
                let (from, to) = (self.text(a(0))?, self.text(a(1))?);
                match (self.storage_file(&from), self.storage_file(&to)) {
                    (Some((v, r)), Some((v2, r2))) => {
                        let into = v == v2 && (r2 == r || r2.strip_prefix(r.as_str()).is_some_and(|t| t.starts_with('/')));
                        if into {
                            0
                        } else {
                            self.files_off(move |f| f.rename(&v, &r, &v2, &r2))?.unwrap_or(false) as u32
                        }
                    }
                    _ => 0,
                }
            }
            Op::FileList => {
                let mut names = match (self.files, self.app_id()) {
                    (Some(f), Some(app)) => f.list(&app),
                    _ => Vec::new(),
                };
                names.retain(|n| crate::file_name_ok(n));
                names.sort();
                let refs: Vec<&str> = names.iter().map(String::as_str).collect();
                self.new_strings(&refs)?
            }
            Op::Send => {
                let text = match a(3) {
                    0 => None,
                    h => Some(self.text(h)?),
                };
                self.send_to(a(0), a(1) as i32, a(2) as i32, text.as_deref()) as u32
            }
            Op::IsolateStart => {
                if a(0) == 0 || a(1) == 0 {
                    return Err(Fault::NullReference);
                }
                let name = self.text(a(1))?;
                self.isolate_start(a(0), &name)
            }
            Op::IsolateSend | Op::IsolateUp => {
                let up = matches!(op, Op::IsolateUp);
                let o = if up { 0 } else { 1 };
                let text = match a(o + 2) {
                    0 => None,
                    h => Some(self.text(h)?),
                };
                // (what it may only read, it gives only to read)
                let region = match a(o + 3) {
                    0 => None,
                    m => {
                        let r = self.region(m)?;
                        Some(crate::memory::Region { memory: r.memory.clone(), writable: r.writable && a(o + 4) != 0 })
                    }
                };
                let note = crate::isolate::Note { what: a(o) as i32, arg: a(o + 1) as i32, text, region };
                (if up { self.send_to_parent(note) } else { self.isolate_send(a(0), note) }) as u32
            }
            Op::IsolateStop => {
                self.isolate_stop(a(0));
                0
            }
            Op::IsolateAlive => self.isolate_alive(a(0)) as u32,
            Op::IsolateInside => self.in_isolate() as u32,
            Op::SendShared => {
                let text = match a(3) {
                    0 => None,
                    h => Some(self.text(h)?),
                };
                let region = self.region(a(4))?.clone();
                self.send_shared(a(0), a(1) as i32, a(2) as i32, text.as_deref(), region, a(5) != 0) as u32
            }
            Op::Received => {
                if a(0) == 0 {
                    return Err(Fault::NullReference);
                }
                match self.received.take() {
                    Some(r) => {
                        self.regions.insert(a(0), r);
                        1
                    }
                    None => 0,
                }
            }
            Op::MemoryMake => {
                if a(0) == 0 {
                    return Err(Fault::NullReference);
                }
                let len = a(1) as i32;
                if len <= 0 || len as usize > crate::memory::MEMORY_MAX {
                    return Ok(0);
                }
                let len = (len as usize).next_multiple_of(4096);
                let memory = match self.shares {
                    Some(s) => s.create(len),
                    None => Some(alloc::sync::Arc::new(crate::memory::HeapMemory::new(len)) as _),
                };
                match memory {
                    Some(memory) => {
                        self.regions.insert(a(0), crate::memory::Region { memory, writable: true });
                        1
                    }
                    None => 0,
                }
            }
            Op::MemorySize => self.region(a(0))?.len() as u32,
            Op::MemoryWritable => self.region(a(0))?.writable as u32,
            Op::MemoryGetByte => {
                let i = usize::try_from(a(1) as i32).map_err(|_| Fault::IndexOutOfRange)?;
                u32::from(self.region(a(0))?.byte(i).ok_or(Fault::IndexOutOfRange)?)
            }
            Op::MemorySetByte => {
                let i = usize::try_from(a(1) as i32).map_err(|_| Fault::IndexOutOfRange)?;
                self.region_writable(a(0))?.set_byte(i, a(2) as u8).ok_or(Fault::IndexOutOfRange)?;
                0
            }
            Op::MemoryGetInt | Op::MemorySetInt => {
                let i = usize::try_from(a(1) as i32).map_err(|_| Fault::IndexOutOfRange)?;
                let r = match op {
                    Op::MemoryGetInt => self.region(a(0))?,
                    _ => self.region_writable(a(0))?,
                };
                let w = r.word(i).ok_or(Fault::IndexOutOfRange)?;
                match op {
                    Op::MemoryGetInt => w.load(core::sync::atomic::Ordering::Acquire),
                    _ => {
                        w.store(a(2), core::sync::atomic::Ordering::Release);
                        0
                    }
                }
            }
            Op::MemoryRead | Op::MemoryWrite | Op::MemoryReadInts | Op::MemoryWriteInts => {
                let ints = matches!(op, Op::MemoryReadInts | Op::MemoryWriteInts);
                let write = matches!(op, Op::MemoryWrite | Op::MemoryWriteInts);
                let r = match write {
                    true => self.region_writable(a(0))?.clone(),
                    false => self.region(a(0))?.clone(),
                };
                let n = self.array_len(a(2))?;
                let (at, start, count) = (a(1) as i32, a(3) as i32, a(4) as i32);
                if at < 0 || start < 0 || count < 0 || start as usize + count as usize > n {
                    return Err(Fault::IndexOutOfRange);
                }
                let (at, start, count) = (at as usize, start as usize, count as usize);
                let size = if ints { 4 } else { 1 };
                if at.saturating_add(count * size) > r.len() || ints && !at.is_multiple_of(4) {
                    return Err(Fault::IndexOutOfRange);
                }
                let words = self.heap.words_mut(a(2)).ok_or(Fault::BadAccess)?;
                if ints {
                    for k in 0..count {
                        let w = r.word(at + 4 * k).ok_or(Fault::IndexOutOfRange)?;
                        match write {
                            true => w.store(words[start + k], core::sync::atomic::Ordering::Relaxed),
                            false => words[start + k] = w.load(core::sync::atomic::Ordering::Relaxed),
                        }
                    }
                } else {
                    // (a byte array: its length, then its bytes packed, little-endian)
                    let bytes = &mut words[1..];
                    for k in 0..count {
                        let (word, shift) = ((start + k) / 4, 8 * ((start + k) % 4));
                        match write {
                            true => {
                                let b = (bytes[word] >> shift) as u8;
                                r.set_byte(at + k, b).ok_or(Fault::IndexOutOfRange)?;
                            }
                            false => {
                                let b = u32::from(r.byte(at + k).ok_or(Fault::IndexOutOfRange)?);
                                bytes[word] = bytes[word] & !(0xff << shift) | b << shift;
                            }
                        }
                    }
                }
                0
            }
        })
    }

    /// `m`'s region (a `SharedMemory` made or taken).
    fn region(&self, m: u32) -> Result<&crate::memory::Region, Fault> {
        if m == 0 {
            return Err(Fault::NullReference);
        }
        self.regions.get(&m).ok_or(Fault::BadAccess)
    }

    /// `m`'s region, if it may write it.
    fn region_writable(&self, m: u32) -> Result<&crate::memory::Region, Fault> {
        let r = self.region(m)?;
        if !r.writable {
            return Err(Fault::PermissionDenied);
        }
        Ok(r)
    }

    /// The package id of the app (the last module loaded; None before one
    /// is): whose files `Ferrite.Files` reaches.
    /// Package `p` as `Ferrite.PackageManager.Describe` gives it:
    /// `key=value` lines (its files' from `Vm::files`).
    fn describe(&self, p: &crate::PackageInfo) -> String {
        use alloc::format;
        use ferrite_format::{permissions, window};
        let one_line = |t: &str| t.replace(['\n', '\r'], " ");
        let yes = |b: bool| if b { "yes" } else { "no" };
        let names = |bits: u32| -> Vec<&str> {
            (permissions::NAMES.iter()).filter(|(_, b)| bits & b != 0).map(|(n, _)| *n).collect()
        };
        let perms = names(p.permissions);
        // (why it asks for each: one a line; NAMES lowest bit first, as the reasons)
        let reasons: String = (perms.iter().zip(&p.reasons))
            .map(|(n, r)| format!("reason.{n}={}\n", one_line(r)))
            .collect();
        let requires: Vec<String> = (p.requires.iter())
            .map(|(id, v)| format!("{id}@{v}"))
            .collect();
        let pids: Vec<String> = p.pids.iter().map(|x| format!("{x}")).collect();
        let (mut data, mut files) = (0u64, 0usize);
        if let Some(f) = self.files {
            for n in f.list(&p.id) {
                data += f.size(&p.id, &n).unwrap_or(0);
                files += 1;
            }
        }
        format!(
            "id={}\nlabel={}\nversion={}\nkind={}\nwindow={}\npermissions={}\ngranted={}\nasked={}\n{reasons}\
             requires={}\nsystem={}\ninstalled={}\nsize={}\ndata={data}\nfiles={files}\npids={}\n",
            p.id,
            one_line(&p.label),
            p.version,
            if p.app { "app" } else { "library" },
            window::name(p.window).unwrap_or("app"),
            perms.join(","),
            names(p.granted & p.permissions).join(","),
            names(p.asked & p.permissions).join(","),
            requires.join(","),
            yes(p.system),
            yes(p.installed),
            p.size,
            pids.join(","),
        )
    }

    /// µs since 2000-01-01 UTC, by the system's wall clock.
    fn wall_us(&self) -> i64 {
        self.now as i64 + self.system.map_or(0, |s| s.wall_offset_us())
    }

    /// Whether the app may reach storage volume `v` (`""` the shared one, else an app's).
    fn may_reach(&self, v: &str) -> bool {
        let own = self.app_id().unwrap_or_default();
        crate::storage::may(v, &own, self.prog.permissions)
    }

    /// The volume and the path in it of storage path `path`, if it names something in one
    /// (not a volume's top) the app may reach.
    fn storage_file(&self, path: &str) -> Option<(String, String)> {
        match crate::storage::place(path)? {
            crate::storage::Place::In(v, r) if !r.is_empty() && self.may_reach(&v) => Some((v, r)),
            _ => None,
        }
    }

    pub(crate) fn app_id(&self) -> Option<String> {
        self.prog.packages.last().map(|p| p.id.clone())
    }

    /// A new `string[]` of `parts`.
    fn new_strings(&mut self, parts: &[&str]) -> Result<u32, Fault> {
        let arr = self.alloc(builtin::ARRAY_REF, parts.len())?;
        // the strings' allocations may collect: keep the array
        self.pinned.push(arr);
        let mut r = Ok(arr);
        for (i, p) in parts.iter().enumerate() {
            match self.new_string(p.as_bytes()) {
                Ok(h) => {
                    self.heap.set(arr, i, h);
                }
                Err(f) => {
                    r = Err(f);
                    break;
                }
            }
        }
        self.pinned.pop();
        r
    }

    /// String `h` as text, null as "".
    fn text_or_empty(&self, h: u32) -> Result<String, Fault> {
        if h == 0 {
            return Ok(String::new());
        }
        self.text(h)
    }

    /// String `h` as text (null faults).
    pub(crate) fn text(&self, h: u32) -> Result<String, Fault> {
        if h == 0 {
            return Err(Fault::NullReference);
        }
        read_str(&self.heap, h).ok_or(Fault::BadAccess)
    }

    /// The elements of array `h` (null faults).
    fn array_words(&self, h: u32) -> Result<Vec<u32>, Fault> {
        let n = self.array_len(h)?;
        let w = self.heap.words(h).ok_or(Fault::BadAccess)?;
        Ok(w[..n].to_vec())
    }
}
