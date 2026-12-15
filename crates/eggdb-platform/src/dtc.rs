//! The machine's distributed transaction coordinator, MS DTC on Windows (#145), which SQL
//! Server's clients use for transactions that span several servers (`TransactionScope`,
//! `BEGIN DISTRIBUTED TRANSACTION`, COM+): a server joins such a transaction as a resource
//! manager, votes when the coordinator asks it to prepare, and commits or aborts when told.
//!
//! [`Coordinator::connect`] reaches the local MS DTC service through its documented OLE
//! Transactions interfaces (`xolehlp.dll`'s `DtcGetTransactionManagerExW`,
//! `ITransactionImport`, `IResourceManager`, `ITransactionResourceAsync` and the rest, as
//! `transact.h`, `txcoord.h` and `txdtc.h` declare them). Other systems have no MS DTC, and
//! `connect` fails there with [`std::io::ErrorKind::Unsupported`].

use std::sync::Arc;

/// The unit of work (the transaction's identifier) MS DTC gives a transaction.
pub type UnitOfWork = [u8; 16];

/// How a resource manager voted when the coordinator asked it to prepare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vote {
    /// Its changes are stored durably and it waits to be told the outcome.
    Prepared,
    /// It changed nothing and leaves the rest of the transaction to the others.
    ReadOnly,
    /// It was the only participant asked in one phase, and it committed.
    CommittedInOnePhase,
    /// It cannot commit: the coordinator aborts the transaction.
    Refused,
}

/// What a resource manager does when the coordinator asks; each request is answered once,
/// through the handle it carries, from any thread and at any later time.
pub trait Resource: Send + Sync {
    /// Prepare the transaction's changes (or, when `single_phase`, commit them at once) and
    /// report the vote through `done`.
    fn prepare(&self, single_phase: bool, done: PrepareDone);
    /// Commit the prepared changes and report through `done`.
    fn commit(&self, done: OutcomeDone);
    /// Abort the changes, prepared or not, and report through `done`.
    fn abort(&self, done: OutcomeDone);
    /// The coordinator stopped: a transaction not yet prepared is aborted; a prepared one
    /// waits for its outcome after the coordinator comes back.
    fn coordinator_down(&self);
}

/// The answer to one [`Resource::prepare`] request.
#[derive(Debug)]
pub struct PrepareDone(os::Reply);

impl PrepareDone {
    /// Tells the coordinator the vote.
    pub fn report(self, vote: Vote) {
        self.0.prepared(vote);
    }
}

/// The answer to one [`Resource::commit`] or [`Resource::abort`] request.
#[derive(Debug)]
pub struct OutcomeDone {
    reply: os::Reply,
    commit: bool,
}

impl OutcomeDone {
    /// Tells the coordinator whether the commit or abort it asked for was done.
    pub fn report(self, done: bool) {
        self.reply.ended(self.commit, done);
    }
}

/// A resource manager's place in one transaction: what identifies it, and the coordinator's
/// objects that keep it enlisted while it is held.
#[derive(Debug)]
pub struct Enlistment {
    /// The transaction's unit of work.
    pub unit_of_work: UnitOfWork,
    /// What [`Coordinator::outcome_after_restart`] needs to learn the outcome of a prepared
    /// transaction after a restart; stored with the prepared changes.
    pub recovery: Vec<u8>,
    /// Whether the transaction asks for serializable isolation.
    pub serializable: bool,
    _held: os::Held,
}

/// A transaction this server began ([`Coordinator::begin_enlisted`]) and ends for the client.
#[derive(Debug)]
pub struct RootTransaction(os::Root);

impl RootTransaction {
    /// Commits (`commit`) or aborts the whole transaction, asking every participant, this
    /// server's own resource manager included, and waits for the outcome: `true` when it
    /// committed, `false` when it was aborted. The calling thread must not be the one that
    /// answers this server's own [`Resource`] requests, or it waits for itself.
    pub fn end(self, commit: bool) -> std::io::Result<bool> {
        self.0.end(commit)
    }
}

/// The local MS DTC service, with this server registered as one resource manager.
#[derive(Debug)]
pub struct Coordinator(os::Coordinator);

impl Coordinator {
    /// Connects to the local MS DTC service and registers a resource manager named `name`
    /// under `id`, which must stay the same across restarts so prepared transactions are
    /// recovered. Fails with [`std::io::ErrorKind::Unsupported`] where there is no MS DTC.
    pub fn connect(name: &str, id: [u8; 16]) -> std::io::Result<Self> {
        os::Coordinator::connect(name, id).map(Self)
    }

    /// The coordinator's whereabouts, which a client's coordinator needs to export a
    /// transaction to this one.
    pub fn whereabouts(&self) -> std::io::Result<Vec<u8>> {
        self.0.whereabouts()
    }

    /// Imports the transaction `cookie` names (exported to this coordinator by the client's)
    /// and enlists `resource` in it.
    pub fn enlist_imported(
        &self,
        cookie: &[u8],
        resource: Arc<dyn Resource>,
    ) -> std::io::Result<Enlistment> {
        self.0.enlist_imported(cookie, resource)
    }

    /// Begins a serializable transaction with `resource` enlisted, for a local transaction
    /// that grows into a distributed one, and gives its propagation token, which the client
    /// turns into the same transaction.
    pub fn begin_enlisted(
        &self,
        resource: Arc<dyn Resource>,
    ) -> std::io::Result<(Enlistment, Vec<u8>, RootTransaction)> {
        self.0.begin_enlisted(resource)
    }

    /// Asks the coordinator how a transaction this resource manager prepared before a
    /// restart ended: `Some(true)` committed, `Some(false)` aborted, `None` not known yet.
    pub fn outcome_after_restart(&self, recovery: &[u8]) -> std::io::Result<Option<bool>> {
        self.0.outcome_after_restart(recovery)
    }

    /// Tells the coordinator every prepared transaction was asked about after a restart.
    pub fn recovery_finished(&self) -> std::io::Result<()> {
        self.0.recovery_finished()
    }
}

#[cfg(not(windows))]
mod os {
    use super::{Enlistment, Resource, RootTransaction, Vote};
    use std::sync::Arc;

    fn unsupported() -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "MS DTC, the coordinator of SQL Server's distributed transactions, runs only on Windows",
        )
    }

    #[derive(Debug)]
    pub(super) enum Coordinator {}

    #[derive(Debug)]
    pub(super) enum Reply {}

    #[derive(Debug)]
    pub(super) enum Held {}

    #[derive(Debug)]
    pub(super) enum Root {}

    impl Reply {
        pub(super) fn prepared(self, _vote: Vote) {
            match self {}
        }

        pub(super) fn ended(self, _commit: bool, _done: bool) {
            match self {}
        }
    }

    impl Root {
        pub(super) fn end(self, _commit: bool) -> std::io::Result<bool> {
            match self {}
        }
    }

    impl Coordinator {
        pub(super) fn connect(_name: &str, _id: [u8; 16]) -> std::io::Result<Self> {
            Err(unsupported())
        }

        pub(super) fn whereabouts(&self) -> std::io::Result<Vec<u8>> {
            match *self {}
        }

        pub(super) fn enlist_imported(
            &self,
            _cookie: &[u8],
            _resource: Arc<dyn Resource>,
        ) -> std::io::Result<Enlistment> {
            match *self {}
        }

        pub(super) fn begin_enlisted(
            &self,
            _resource: Arc<dyn Resource>,
        ) -> std::io::Result<(Enlistment, Vec<u8>, RootTransaction)> {
            match *self {}
        }

        pub(super) fn outcome_after_restart(&self, _recovery: &[u8]) -> std::io::Result<Option<bool>> {
            match *self {}
        }

        pub(super) fn recovery_finished(&self) -> std::io::Result<()> {
            match *self {}
        }
    }
}

#[cfg(windows)]
mod os {
    use super::{Enlistment, OutcomeDone, PrepareDone, Resource, RootTransaction, UnitOfWork, Vote};
    use std::ffi::c_void;
    use std::ptr::{NonNull, null_mut};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    type HResult = i32;
    type Raw = *mut c_void;

    const S_OK: HResult = 0;
    const E_FAIL: HResult = 0x8000_4005_u32 as i32;
    const E_NOINTERFACE: HResult = 0x8000_4002_u32 as i32;
    const E_POINTER: HResult = 0x8000_4003_u32 as i32;
    const XACT_S_READONLY: HResult = 0x0004_D002;
    const XACT_S_SINGLEPHASE: HResult = 0x0004_D009;
    const XACT_E_ABORTED: HResult = 0x8004_D019_u32 as i32;
    const ISOLATIONLEVEL_SERIALIZABLE: i32 = 0x0010_0000;
    const ISOLATIONLEVEL_UNSPECIFIED: i32 = -1;
    const XACTSTAT_ABORTED: u32 = 0x200;
    const XACTSTAT_COMMITTED: u32 = 0x400;
    const XACTSTAT_FORCED_ABORT: u32 = 0x8000;
    const XACTSTAT_FORCED_COMMIT: u32 = 0x1_0000;
    const XACTSTAT_HEURISTIC_ABORT: u32 = 0x800;
    const XACTSTAT_HEURISTIC_COMMIT: u32 = 0x1000;
    const REENLIST_TIMEOUT_MILLISECONDS: u32 = 5_000;

    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    impl Guid {
        const fn new(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Self {
            Self { data1, data2, data3, data4 }
        }

        fn from_bytes(bytes: [u8; 16]) -> Self {
            let [a, b, c, d, e, f, g, h, rest @ ..] = bytes;
            Self {
                data1: u32::from_le_bytes([a, b, c, d]),
                data2: u16::from_le_bytes([e, f]),
                data3: u16::from_le_bytes([g, h]),
                data4: rest,
            }
        }
    }

    const IID_IUNKNOWN: Guid = Guid::new(0, 0, 0, [0xC0, 0, 0, 0, 0, 0, 0, 0x46]);
    const IID_ITRANSACTION: Guid =
        Guid::new(0x0fb1_5084, 0xaf41, 0x11ce, [0xbd, 0x2b, 0x20, 0x4c, 0x4f, 0x4f, 0x50, 0x20]);
    const IID_ITRANSACTION_DISPENSER: Guid =
        Guid::new(0x3A6A_D9E1, 0x23B9, 0x11cf, [0xAD, 0x60, 0x00, 0xAA, 0x00, 0xA7, 0x4C, 0xCD]);
    const IID_ITRANSACTION_RESOURCE_ASYNC: Guid =
        Guid::new(0x69E9_71F0, 0x23CE, 0x11cf, [0xAD, 0x60, 0x00, 0xAA, 0x00, 0xA7, 0x4C, 0xCD]);
    const IID_ITRANSACTION_IMPORT_WHEREABOUTS: Guid =
        Guid::new(0x0141_fda4, 0x8fc0, 0x11ce, [0xbd, 0x18, 0x20, 0x4c, 0x4f, 0x4f, 0x50, 0x20]);
    const IID_ITRANSACTION_IMPORT: Guid =
        Guid::new(0xE1CF_9B5A, 0x8745, 0x11ce, [0xA9, 0xBA, 0x00, 0xAA, 0x00, 0x6C, 0x37, 0x06]);
    const IID_IRESOURCE_MANAGER_SINK: Guid =
        Guid::new(0x0D56_3181, 0xDEFB, 0x11ce, [0xAE, 0xD1, 0x00, 0xAA, 0x00, 0x51, 0xE2, 0xC4]);
    const IID_IRESOURCE_MANAGER_FACTORY: Guid =
        Guid::new(0x1374_1d20, 0x87eb, 0x11ce, [0x80, 0x81, 0x00, 0x80, 0xc7, 0x58, 0x52, 0x7e]);
    const IID_IPREPARE_INFO: Guid =
        Guid::new(0x80c7_bfd0, 0x87ee, 0x11ce, [0x80, 0x81, 0x00, 0x80, 0xc7, 0x58, 0x52, 0x7e]);
    const IID_ITRANSACTION_TRANSMITTER_FACTORY: Guid =
        Guid::new(0x5931_3E00, 0xB36C, 0x11cf, [0xA5, 0x39, 0x00, 0xAA, 0x00, 0x68, 0x87, 0xC3]);

    #[link(name = "xolehlp")]
    unsafe extern "C" {
        fn DtcGetTransactionManagerExW(
            host: *mut u16,
            transaction_manager: *mut u16,
            iid: *const Guid,
            options: u32,
            configuration: *mut c_void,
            object: *mut Raw,
        ) -> HResult;
    }

    #[repr(C)]
    struct UnknownVtbl {
        query_interface: unsafe extern "system" fn(Raw, *const Guid, *mut Raw) -> HResult,
        add_ref: unsafe extern "system" fn(Raw) -> u32,
        release: unsafe extern "system" fn(Raw) -> u32,
    }

    #[repr(C)]
    struct TransactionVtbl {
        unknown: UnknownVtbl,
        commit: unsafe extern "system" fn(Raw, i32, u32, u32) -> HResult,
        abort: unsafe extern "system" fn(Raw, *mut c_void, i32, i32) -> HResult,
        _get_transaction_info: unsafe extern "system" fn(Raw, *mut c_void) -> HResult,
    }

    #[repr(C)]
    struct DispenserVtbl {
        unknown: UnknownVtbl,
        _get_options_object: unsafe extern "system" fn(Raw, *mut Raw) -> HResult,
        begin_transaction: unsafe extern "system" fn(Raw, Raw, i32, u32, Raw, *mut Raw) -> HResult,
    }

    #[repr(C)]
    struct WhereaboutsVtbl {
        unknown: UnknownVtbl,
        get_whereabouts_size: unsafe extern "system" fn(Raw, *mut u32) -> HResult,
        get_whereabouts: unsafe extern "system" fn(Raw, u32, *mut u8, *mut u32) -> HResult,
    }

    #[repr(C)]
    struct ImportVtbl {
        unknown: UnknownVtbl,
        import: unsafe extern "system" fn(Raw, u32, *mut u8, *mut Guid, *mut Raw) -> HResult,
    }

    #[repr(C)]
    struct ResourceManagerFactoryVtbl {
        unknown: UnknownVtbl,
        create: unsafe extern "system" fn(Raw, *mut Guid, *mut u8, Raw, *mut Raw) -> HResult,
    }

    #[repr(C)]
    struct ResourceManagerVtbl {
        unknown: UnknownVtbl,
        enlist: unsafe extern "system" fn(Raw, Raw, Raw, *mut UnitOfWork, *mut i32, *mut Raw) -> HResult,
        reenlist: unsafe extern "system" fn(Raw, *mut u8, u32, u32, *mut u32) -> HResult,
        reenlistment_complete: unsafe extern "system" fn(Raw) -> HResult,
        _get_distributed_transaction_manager: unsafe extern "system" fn(Raw, *const Guid, *mut Raw) -> HResult,
    }

    #[repr(C)]
    struct EnlistmentVtbl {
        unknown: UnknownVtbl,
        prepare_request_done: unsafe extern "system" fn(Raw, HResult, Raw, *mut c_void) -> HResult,
        commit_request_done: unsafe extern "system" fn(Raw, HResult) -> HResult,
        abort_request_done: unsafe extern "system" fn(Raw, HResult) -> HResult,
    }

    #[repr(C)]
    struct PrepareInfoVtbl {
        unknown: UnknownVtbl,
        get_prepare_info_size: unsafe extern "system" fn(Raw, *mut u32) -> HResult,
        get_prepare_info: unsafe extern "system" fn(Raw, *mut u8) -> HResult,
    }

    #[repr(C)]
    struct TransmitterFactoryVtbl {
        unknown: UnknownVtbl,
        create: unsafe extern "system" fn(Raw, *mut Raw) -> HResult,
    }

    #[repr(C)]
    struct TransmitterVtbl {
        unknown: UnknownVtbl,
        set: unsafe extern "system" fn(Raw, Raw) -> HResult,
        get_propagation_token_size: unsafe extern "system" fn(Raw, *mut u32) -> HResult,
        marshal_propagation_token: unsafe extern "system" fn(Raw, u32, *mut u8, *mut u32) -> HResult,
        _unmarshal_return_token: unsafe extern "system" fn(Raw, u32, *mut u8) -> HResult,
        _reset: unsafe extern "system" fn(Raw) -> HResult,
    }

    #[repr(C)]
    struct ResourceAsyncVtbl {
        unknown: UnknownVtbl,
        prepare_request: unsafe extern "system" fn(Raw, i32, u32, i32, i32) -> HResult,
        commit_request: unsafe extern "system" fn(Raw, u32, *mut UnitOfWork) -> HResult,
        abort_request: unsafe extern "system" fn(Raw, *mut c_void, i32, *mut UnitOfWork) -> HResult,
        tm_down: unsafe extern "system" fn(Raw) -> HResult,
    }

    #[repr(C)]
    struct SinkVtbl {
        unknown: UnknownVtbl,
        tm_down: unsafe extern "system" fn(Raw) -> HResult,
    }

    fn failed(what: &str, result: HResult) -> std::io::Error {
        std::io::Error::other(format!("MS DTC: {what} failed with HRESULT 0x{:08X}", result as u32))
    }

    fn check(what: &str, result: HResult) -> std::io::Result<()> {
        if result < 0 { Err(failed(what, result)) } else { Ok(()) }
    }

    fn length(bytes: &[u8]) -> std::io::Result<u32> {
        u32::try_from(bytes.len())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "MS DTC: the data is too long"))
    }

    /// One counted reference to a COM object of MS DTC's, which are free-threaded.
    struct ComPtr(NonNull<c_void>);

    // SAFETY: MS DTC's OLE Transactions objects are free-threaded: any thread may call them.
    unsafe impl Send for ComPtr {}
    // SAFETY: MS DTC's free-threaded objects synchronise the calls made through shared references.
    unsafe impl Sync for ComPtr {}

    impl std::fmt::Debug for ComPtr {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("ComPtr")
        }
    }

    impl ComPtr {
        /// # Safety
        /// `raw` is null or a COM interface pointer whose one reference the caller hands over.
        unsafe fn owned(raw: Raw) -> std::io::Result<Self> {
            NonNull::new(raw)
                .map(Self)
                .ok_or_else(|| std::io::Error::other("MS DTC returned no object"))
        }

        fn raw(&self) -> Raw {
            self.0.as_ptr()
        }

        /// # Safety
        /// `V` is the vtable layout of an interface this pointer was obtained as.
        unsafe fn vtable<V>(&self) -> &V {
            let table = self.0.as_ptr().cast::<*const V>();
            // SAFETY: a COM interface pointer points at a pointer to its vtable.
            let table = unsafe { *table };
            // SAFETY: the caller promises `V` is this interface's vtable, alive as long as the object.
            unsafe { &*table }
        }

        fn unknown(&self) -> &UnknownVtbl {
            // SAFETY: every COM vtable starts with IUnknown's three methods.
            unsafe { self.vtable::<UnknownVtbl>() }
        }

        fn query(&self, iid: &Guid, what: &str) -> std::io::Result<Self> {
            let mut raw = null_mut();
            // SAFETY: `raw` is a valid out pointer; QueryInterface stores an owned reference.
            let result = unsafe { (self.unknown().query_interface)(self.raw(), iid, &mut raw) };
            check(what, result)?;
            // SAFETY: a successful QueryInterface hands over one reference.
            unsafe { Self::owned(raw) }
        }
    }

    impl Clone for ComPtr {
        fn clone(&self) -> Self {
            // SAFETY: adding a reference to a live object.
            unsafe { (self.unknown().add_ref)(self.raw()) };
            Self(self.0)
        }
    }

    impl Drop for ComPtr {
        fn drop(&mut self) {
            // SAFETY: this value owns one reference, given back here once.
            unsafe { (self.unknown().release)(self.raw()) };
        }
    }

    /// The enlistment slot an answer goes through: MS DTC's `ITransactionEnlistmentAsync`,
    /// known once `Enlist` returns.
    type Slot = Arc<Mutex<Option<ComPtr>>>;

    #[derive(Debug)]
    pub(super) struct Reply(Slot);

    impl Reply {
        fn enlistment(&self) -> Option<ComPtr> {
            self.0.lock().ok().and_then(|slot| slot.clone())
        }

        pub(super) fn prepared(self, vote: Vote) {
            let Some(enlistment) = self.enlistment() else {
                return;
            };
            let result = match vote {
                Vote::Prepared => S_OK,
                Vote::ReadOnly => XACT_S_READONLY,
                Vote::CommittedInOnePhase => XACT_S_SINGLEPHASE,
                Vote::Refused => E_FAIL,
            };
            // SAFETY: the slot holds an ITransactionEnlistmentAsync.
            let table = unsafe { enlistment.vtable::<EnlistmentVtbl>() };
            // SAFETY: PrepareRequestDone takes no moniker and no reason here.
            unsafe { (table.prepare_request_done)(enlistment.raw(), result, null_mut(), null_mut()) };
        }

        pub(super) fn ended(self, commit: bool, done: bool) {
            let Some(enlistment) = self.enlistment() else {
                return;
            };
            let result = if done { S_OK } else { E_FAIL };
            // SAFETY: the slot holds an ITransactionEnlistmentAsync.
            let table = unsafe { enlistment.vtable::<EnlistmentVtbl>() };
            if commit {
                // SAFETY: answering the commit request MS DTC made.
                unsafe { (table.commit_request_done)(enlistment.raw(), result) };
            } else {
                // SAFETY: answering the abort request MS DTC made.
                unsafe { (table.abort_request_done)(enlistment.raw(), result) };
            }
        }
    }

    /// The `ITransactionResourceAsync` object MS DTC calls for one enlistment.
    #[repr(C)]
    struct ResourceObject {
        _vtable: *const ResourceAsyncVtbl,
        references: AtomicU32,
        resource: Arc<dyn Resource>,
        slot: Slot,
    }

    static RESOURCE_VTABLE: ResourceAsyncVtbl = ResourceAsyncVtbl {
        unknown: UnknownVtbl {
            query_interface: resource_query_interface,
            add_ref: resource_add_ref,
            release: resource_release,
        },
        prepare_request: resource_prepare_request,
        commit_request: resource_commit_request,
        abort_request: resource_abort_request,
        tm_down: resource_tm_down,
    };

    /// # Safety
    /// `this` is a pointer [`new_resource_object`] made, still referenced.
    unsafe fn resource_object<'a>(this: Raw) -> &'a ResourceObject {
        // SAFETY: the caller promises `this` is a live ResourceObject.
        unsafe { &*this.cast::<ResourceObject>() }
    }

    unsafe extern "system" fn resource_query_interface(this: Raw, iid: *const Guid, out: *mut Raw) -> HResult {
        if out.is_null() || iid.is_null() {
            return E_POINTER;
        }
        // SAFETY: MS DTC passes a valid interface identifier.
        let iid = unsafe { *iid };
        if iid != IID_IUNKNOWN && iid != IID_ITRANSACTION_RESOURCE_ASYNC {
            // SAFETY: `out` is a valid out pointer.
            unsafe { *out = null_mut() };
            return E_NOINTERFACE;
        }
        // SAFETY: `this` is this object, still referenced by the caller.
        unsafe { resource_add_ref(this) };
        // SAFETY: `out` is a valid out pointer.
        unsafe { *out = this };
        S_OK
    }

    unsafe extern "system" fn resource_add_ref(this: Raw) -> u32 {
        // SAFETY: `this` is a live ResourceObject.
        let object = unsafe { resource_object(this) };
        object.references.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn resource_release(this: Raw) -> u32 {
        // SAFETY: `this` is a live ResourceObject.
        let object = unsafe { resource_object(this) };
        let left = object.references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            // SAFETY: the last reference is gone; the object came from `Box::into_raw`.
            drop(unsafe { Box::from_raw(this.cast::<ResourceObject>()) });
        }
        left
    }

    unsafe extern "system" fn resource_prepare_request(
        this: Raw,
        _retaining: i32,
        _flags: u32,
        _want_moniker: i32,
        single_phase: i32,
    ) -> HResult {
        // SAFETY: `this` is a live ResourceObject.
        let object = unsafe { resource_object(this) };
        let done = PrepareDone(Reply(Arc::clone(&object.slot)));
        object.resource.prepare(single_phase != 0, done);
        S_OK
    }

    unsafe extern "system" fn resource_commit_request(this: Raw, _flags: u32, _new_unit: *mut UnitOfWork) -> HResult {
        // SAFETY: `this` is a live ResourceObject.
        let object = unsafe { resource_object(this) };
        object.resource.commit(OutcomeDone {
            reply: Reply(Arc::clone(&object.slot)),
            commit: true,
        });
        S_OK
    }

    unsafe extern "system" fn resource_abort_request(
        this: Raw,
        _reason: *mut c_void,
        _retaining: i32,
        _new_unit: *mut UnitOfWork,
    ) -> HResult {
        // SAFETY: `this` is a live ResourceObject.
        let object = unsafe { resource_object(this) };
        object.resource.abort(OutcomeDone {
            reply: Reply(Arc::clone(&object.slot)),
            commit: false,
        });
        S_OK
    }

    unsafe extern "system" fn resource_tm_down(this: Raw) -> HResult {
        // SAFETY: `this` is a live ResourceObject.
        let object = unsafe { resource_object(this) };
        object.resource.coordinator_down();
        S_OK
    }

    fn new_resource_object(resource: Arc<dyn Resource>, slot: Slot) -> std::io::Result<ComPtr> {
        let object = Box::new(ResourceObject {
            _vtable: &RESOURCE_VTABLE,
            references: AtomicU32::new(1),
            resource,
            slot,
        });
        // SAFETY: the box holds one reference, handed to the ComPtr.
        unsafe { ComPtr::owned(Box::into_raw(object).cast()) }
    }

    /// The `IResourceManagerSink` MS DTC tells when it stops; each enlistment hears it too.
    #[repr(C)]
    struct SinkObject {
        _vtable: *const SinkVtbl,
        references: AtomicU32,
    }

    static SINK_VTABLE: SinkVtbl = SinkVtbl {
        unknown: UnknownVtbl {
            query_interface: sink_query_interface,
            add_ref: sink_add_ref,
            release: sink_release,
        },
        tm_down: sink_tm_down,
    };

    unsafe extern "system" fn sink_query_interface(this: Raw, iid: *const Guid, out: *mut Raw) -> HResult {
        if out.is_null() || iid.is_null() {
            return E_POINTER;
        }
        // SAFETY: MS DTC passes a valid interface identifier.
        let iid = unsafe { *iid };
        if iid != IID_IUNKNOWN && iid != IID_IRESOURCE_MANAGER_SINK {
            // SAFETY: `out` is a valid out pointer.
            unsafe { *out = null_mut() };
            return E_NOINTERFACE;
        }
        // SAFETY: `this` is this object, still referenced by the caller.
        unsafe { sink_add_ref(this) };
        // SAFETY: `out` is a valid out pointer.
        unsafe { *out = this };
        S_OK
    }

    unsafe extern "system" fn sink_add_ref(this: Raw) -> u32 {
        // SAFETY: `this` is a live SinkObject.
        let object = unsafe { &*this.cast::<SinkObject>() };
        object.references.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn sink_release(this: Raw) -> u32 {
        // SAFETY: `this` is a live SinkObject.
        let object = unsafe { &*this.cast::<SinkObject>() };
        let left = object.references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            // SAFETY: the last reference is gone; the object came from `Box::into_raw`.
            drop(unsafe { Box::from_raw(this.cast::<SinkObject>()) });
        }
        left
    }

    unsafe extern "system" fn sink_tm_down(_this: Raw) -> HResult {
        S_OK
    }

    fn new_sink_object() -> std::io::Result<ComPtr> {
        let object = Box::new(SinkObject {
            _vtable: &SINK_VTABLE,
            references: AtomicU32::new(1),
        });
        // SAFETY: the box holds one reference, handed to the ComPtr.
        unsafe { ComPtr::owned(Box::into_raw(object).cast()) }
    }

    #[derive(Debug)]
    pub(super) struct Held {
        _transaction: ComPtr,
        _resource: ComPtr,
        _enlistment: ComPtr,
    }

    #[derive(Debug)]
    pub(super) struct Root(ComPtr);

    impl Root {
        pub(super) fn end(self, commit: bool) -> std::io::Result<bool> {
            // SAFETY: the pointer is an ITransaction.
            let table = unsafe { self.0.vtable::<TransactionVtbl>() };
            if commit {
                // SAFETY: a synchronous commit, not retaining, with default flags.
                let result = unsafe { (table.commit)(self.0.raw(), 0, 0, 0) };
                match result {
                    XACT_E_ABORTED => Ok(false),
                    result => check("committing the transaction", result).map(|()| true),
                }
            } else {
                // SAFETY: a synchronous abort without a reason, not retaining.
                let result = unsafe { (table.abort)(self.0.raw(), null_mut(), 0, 0) };
                check("aborting the transaction", result).map(|()| false)
            }
        }
    }

    #[derive(Debug)]
    pub(super) struct Coordinator {
        dispenser: ComPtr,
        resource_manager: ComPtr,
        _sink: ComPtr,
    }

    impl Coordinator {
        pub(super) fn connect(name: &str, id: [u8; 16]) -> std::io::Result<Self> {
            let mut raw = null_mut();
            // SAFETY: the local coordinator, default options, and a valid out pointer.
            let result = unsafe {
                DtcGetTransactionManagerExW(null_mut(), null_mut(), &IID_ITRANSACTION_DISPENSER, 0, null_mut(), &mut raw)
            };
            check("reaching the MS DTC service", result)?;
            // SAFETY: a successful call hands over one reference.
            let dispenser = unsafe { ComPtr::owned(raw) }?;
            let factory = dispenser.query(&IID_IRESOURCE_MANAGER_FACTORY, "finding the resource manager factory")?;
            let sink = new_sink_object()?;
            let mut name: Vec<u8> = name.bytes().filter(|&byte| byte != 0 && byte.is_ascii()).collect();
            name.push(0);
            let mut id = Guid::from_bytes(id);
            let mut manager = null_mut();
            // SAFETY: the pointer is an IResourceManagerFactory.
            let table = unsafe { factory.vtable::<ResourceManagerFactoryVtbl>() };
            // SAFETY: a valid identifier, a NUL-terminated name, our sink and an out pointer.
            let result = unsafe { (table.create)(factory.raw(), &mut id, name.as_mut_ptr(), sink.raw(), &mut manager) };
            check("registering the resource manager", result)?;
            // SAFETY: a successful Create hands over one reference.
            let resource_manager = unsafe { ComPtr::owned(manager) }?;
            Ok(Self {
                dispenser,
                resource_manager,
                _sink: sink,
            })
        }

        pub(super) fn whereabouts(&self) -> std::io::Result<Vec<u8>> {
            let whereabouts =
                self.dispenser.query(&IID_ITRANSACTION_IMPORT_WHEREABOUTS, "finding the coordinator's whereabouts")?;
            // SAFETY: the pointer is an ITransactionImportWhereabouts.
            let table = unsafe { whereabouts.vtable::<WhereaboutsVtbl>() };
            let mut size = 0u32;
            // SAFETY: a valid out pointer.
            let result = unsafe { (table.get_whereabouts_size)(whereabouts.raw(), &mut size) };
            check("measuring the coordinator's whereabouts", result)?;
            let mut bytes = vec![0u8; size as usize];
            let mut used = 0u32;
            // SAFETY: `bytes` has `size` bytes to fill, and `used` is a valid out pointer.
            let result = unsafe { (table.get_whereabouts)(whereabouts.raw(), size, bytes.as_mut_ptr(), &mut used) };
            check("reading the coordinator's whereabouts", result)?;
            bytes.truncate(used as usize);
            Ok(bytes)
        }

        fn enlist(&self, transaction: ComPtr, resource: Arc<dyn Resource>) -> std::io::Result<Enlistment> {
            let slot: Slot = Arc::new(Mutex::new(None));
            let object = new_resource_object(resource, Arc::clone(&slot))?;
            let mut unit_of_work: UnitOfWork = [0; 16];
            let mut isolation = ISOLATIONLEVEL_UNSPECIFIED;
            let mut raw = null_mut();
            // SAFETY: the pointer is an IResourceManager.
            let table = unsafe { self.resource_manager.vtable::<ResourceManagerVtbl>() };
            // SAFETY: a live transaction, our resource object and valid out pointers.
            let result = unsafe {
                (table.enlist)(
                    self.resource_manager.raw(),
                    transaction.raw(),
                    object.raw(),
                    &mut unit_of_work,
                    &mut isolation,
                    &mut raw,
                )
            };
            check("enlisting in the transaction", result)?;
            // SAFETY: a successful Enlist hands over one reference.
            let enlistment = unsafe { ComPtr::owned(raw) }?;
            if let Ok(mut held) = slot.lock() {
                *held = Some(enlistment.clone());
            }
            let recovery = prepare_info(&enlistment)?;
            Ok(Enlistment {
                unit_of_work,
                recovery,
                serializable: matches!(isolation, ISOLATIONLEVEL_SERIALIZABLE | ISOLATIONLEVEL_UNSPECIFIED),
                _held: Held {
                    _transaction: transaction,
                    _resource: object,
                    _enlistment: enlistment,
                },
            })
        }

        pub(super) fn enlist_imported(&self, cookie: &[u8], resource: Arc<dyn Resource>) -> std::io::Result<Enlistment> {
            let import = self.dispenser.query(&IID_ITRANSACTION_IMPORT, "finding the transaction importer")?;
            let mut cookie = cookie.to_vec();
            let mut iid = IID_ITRANSACTION;
            let mut raw = null_mut();
            // SAFETY: the pointer is an ITransactionImport.
            let table = unsafe { import.vtable::<ImportVtbl>() };
            // SAFETY: the cookie's bytes, an interface identifier and a valid out pointer.
            let result = unsafe { (table.import)(import.raw(), length(&cookie)?, cookie.as_mut_ptr(), &mut iid, &mut raw) };
            check("importing the transaction", result)?;
            // SAFETY: a successful Import hands over one reference.
            let transaction = unsafe { ComPtr::owned(raw) }?;
            self.enlist(transaction, resource)
        }

        pub(super) fn begin_enlisted(
            &self,
            resource: Arc<dyn Resource>,
        ) -> std::io::Result<(Enlistment, Vec<u8>, RootTransaction)> {
            let mut raw = null_mut();
            // SAFETY: the pointer is an ITransactionDispenser.
            let table = unsafe { self.dispenser.vtable::<DispenserVtbl>() };
            // SAFETY: no outer object, serializable isolation, no options, a valid out pointer.
            let result = unsafe {
                (table.begin_transaction)(self.dispenser.raw(), null_mut(), ISOLATIONLEVEL_SERIALIZABLE, 0, null_mut(), &mut raw)
            };
            check("beginning a transaction", result)?;
            // SAFETY: a successful BeginTransaction hands over one reference.
            let transaction = unsafe { ComPtr::owned(raw) }?;
            let token = propagation_token(&self.dispenser, &transaction)?;
            let root = RootTransaction(Root(transaction.clone()));
            let enlistment = self.enlist(transaction, resource)?;
            Ok((enlistment, token, root))
        }

        pub(super) fn outcome_after_restart(&self, recovery: &[u8]) -> std::io::Result<Option<bool>> {
            let mut recovery = recovery.to_vec();
            let mut status = 0u32;
            // SAFETY: the pointer is an IResourceManager.
            let table = unsafe { self.resource_manager.vtable::<ResourceManagerVtbl>() };
            // SAFETY: the prepare information, a timeout and a valid out pointer.
            let result = unsafe {
                (table.reenlist)(
                    self.resource_manager.raw(),
                    recovery.as_mut_ptr(),
                    length(&recovery)?,
                    REENLIST_TIMEOUT_MILLISECONDS,
                    &mut status,
                )
            };
            check("asking for a prepared transaction's outcome", result)?;
            Ok(
                if status & (XACTSTAT_COMMITTED | XACTSTAT_FORCED_COMMIT | XACTSTAT_HEURISTIC_COMMIT) != 0 {
                    Some(true)
                } else if status & (XACTSTAT_ABORTED | XACTSTAT_FORCED_ABORT | XACTSTAT_HEURISTIC_ABORT) != 0 {
                    Some(false)
                } else {
                    None
                },
            )
        }

        pub(super) fn recovery_finished(&self) -> std::io::Result<()> {
            // SAFETY: the pointer is an IResourceManager.
            let table = unsafe { self.resource_manager.vtable::<ResourceManagerVtbl>() };
            // SAFETY: no arguments.
            let result = unsafe { (table.reenlistment_complete)(self.resource_manager.raw()) };
            check("finishing recovery", result)
        }
    }

    fn prepare_info(enlistment: &ComPtr) -> std::io::Result<Vec<u8>> {
        let info = enlistment.query(&IID_IPREPARE_INFO, "finding the prepare information")?;
        // SAFETY: the pointer is an IPrepareInfo.
        let table = unsafe { info.vtable::<PrepareInfoVtbl>() };
        let mut size = 0u32;
        // SAFETY: a valid out pointer.
        let result = unsafe { (table.get_prepare_info_size)(info.raw(), &mut size) };
        check("measuring the prepare information", result)?;
        let mut bytes = vec![0u8; size as usize];
        // SAFETY: `bytes` has the `size` bytes the call fills.
        let result = unsafe { (table.get_prepare_info)(info.raw(), bytes.as_mut_ptr()) };
        check("reading the prepare information", result)?;
        Ok(bytes)
    }

    fn propagation_token(dispenser: &ComPtr, transaction: &ComPtr) -> std::io::Result<Vec<u8>> {
        let factory = dispenser.query(&IID_ITRANSACTION_TRANSMITTER_FACTORY, "finding the transmitter factory")?;
        let mut raw = null_mut();
        // SAFETY: the pointer is an ITransactionTransmitterFactory.
        let table = unsafe { factory.vtable::<TransmitterFactoryVtbl>() };
        // SAFETY: a valid out pointer.
        let result = unsafe { (table.create)(factory.raw(), &mut raw) };
        check("creating a transmitter", result)?;
        // SAFETY: a successful Create hands over one reference.
        let transmitter = unsafe { ComPtr::owned(raw) }?;
        // SAFETY: the pointer is an ITransactionTransmitter.
        let table = unsafe { transmitter.vtable::<TransmitterVtbl>() };
        // SAFETY: a live transaction.
        let result = unsafe { (table.set)(transmitter.raw(), transaction.raw()) };
        check("setting the transmitted transaction", result)?;
        let mut size = 0u32;
        // SAFETY: a valid out pointer.
        let result = unsafe { (table.get_propagation_token_size)(transmitter.raw(), &mut size) };
        check("measuring the propagation token", result)?;
        let mut token = vec![0u8; size as usize];
        let mut used = 0u32;
        // SAFETY: `token` has `size` bytes to fill, and `used` is a valid out pointer.
        let result = unsafe { (table.marshal_propagation_token)(transmitter.raw(), size, token.as_mut_ptr(), &mut used) };
        check("writing the propagation token", result)?;
        token.truncate(used as usize);
        Ok(token)
    }
}
