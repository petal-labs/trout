//! Which runtime subsystem owns each opcode, and the C ABI symbol pair it is reached through.
//!
//! Lowering, the backends, the interpreter and the ABI shims all read this one map, so they
//! cannot disagree about where an op goes.
use super::Op;

/// The code every runtime entry point returns for an op it does not handle.
pub const UNKNOWN_OP: i64 = -1;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Subsystem {
    Core,
    Fs,
    Net,
    Tls,
    Compress,
    CryptoHash,
    CryptoAead,
    CryptoSig,
    Process,
    Thread,
}

impl Subsystem {
    pub const ALL: [Subsystem; 10] = [
        Self::Core,
        Self::Fs,
        Self::Net,
        Self::Tls,
        Self::Compress,
        Self::CryptoHash,
        Self::CryptoAead,
        Self::CryptoSig,
        Self::Process,
        Self::Thread,
    ];

    /// The `trout_rt_*_input` symbol that takes this subsystem's read-only ops.
    pub fn input_symbol(self) -> &'static str {
        match self {
            Self::Core => "trout_rt_input",
            Self::Fs => "trout_rt_fs_input",
            Self::Net => "trout_rt_net_input",
            Self::Tls => "trout_rt_tls_input",
            Self::Compress => "trout_rt_compress_input",
            Self::CryptoHash => "trout_rt_crypto_hash_input",
            Self::CryptoAead => "trout_rt_crypto_aead_input",
            Self::CryptoSig => "trout_rt_crypto_sig_input",
            Self::Process => "trout_rt_process_input",
            Self::Thread => "trout_rt_thread_input",
        }
    }

    /// The `trout_rt_*_output` symbol that takes this subsystem's ops that write a buffer.
    pub fn output_symbol(self) -> &'static str {
        match self {
            Self::Core => "trout_rt_output",
            Self::Fs => "trout_rt_fs_output",
            Self::Net => "trout_rt_net_output",
            Self::Tls => "trout_rt_tls_output",
            Self::Compress => "trout_rt_compress_output",
            Self::CryptoHash => "trout_rt_crypto_hash_output",
            Self::CryptoAead => "trout_rt_crypto_aead_output",
            Self::CryptoSig => "trout_rt_crypto_sig_output",
            Self::Process => "trout_rt_process_output",
            Self::Thread => "trout_rt_thread_output",
        }
    }

    /// The subsystem behind a runtime I/O symbol, and whether it is the output (writing) half.
    pub fn from_symbol(name: &str) -> Option<(Subsystem, bool)> {
        Self::ALL.into_iter().find_map(|s| {
            if name == s.input_symbol() {
                Some((s, false))
            } else if name == s.output_symbol() {
                Some((s, true))
            } else {
                None
            }
        })
    }

    /// The symbol lowering calls for `op`.
    pub fn symbol_for(op: Op) -> &'static str {
        let s = op.subsystem();
        if op.writes() {
            s.output_symbol()
        } else {
            s.input_symbol()
        }
    }

    /// False when `op` is a known opcode that belongs to another subsystem.
    /// Unassigned numbers pass, so they keep reaching the existing unknown-op handling.
    pub fn admits(self, op: i64) -> bool {
        Op::from_i64(op).is_none_or(|op| op.subsystem() == self)
    }
}

impl Op {
    /// The subsystem that owns this op.
    pub fn subsystem(self) -> Subsystem {
        use Subsystem::*;
        match self {
            Self::ParseDecimal
            | Self::WriteDecimal
            | Self::WriteDecimalFixed
            | Self::DecimalPrecision
            | Self::ParseDecimalF32
            | Self::WriteDecimalF32
            | Self::WriteDecimalFixedF32
            | Self::Stdout
            | Self::Stderr
            | Self::Stdin
            | Self::IsTty
            | Self::ArgCount
            | Self::Arg
            | Self::CurrentDir
            | Self::Var
            | Self::EnvVars
            | Self::EnvKey
            | Self::EnvSet
            | Self::EnvRemove
            | Self::EnvSetDir
            | Self::EnvExe
            | Self::EnvTempDir
            | Self::EnvHomeDir
            | Self::ClockNow
            | Self::ClockSleep
            | Self::ClockNowNs
            | Self::ClockSleepNs
            | Self::ClockRealtime
            | Self::ClockInstant
            | Self::RandFill
            | Self::RandSecureFill
            | Self::SignalListen
            | Self::SignalWait
            | Self::Zeroize
            | Self::CtEqWord
            | Self::ScopeBegin
            | Self::ScopeTask
            | Self::ScopeWait
            | Self::ScopeCancel
            | Self::ScopeEnd
            | Self::ScopeBeginMany
            | Self::ScopePark
            | Self::ScopeResume
            | Self::ChannelNew
            | Self::ChannelWaitSend
            | Self::ChannelWaitRecv
            | Self::ChannelSent
            | Self::ChannelReceived
            | Self::ChannelClosed
            | Self::GroupBegin
            | Self::GroupReserve
            | Self::GroupReleasePermit
            | Self::GroupSpawnReserved
            | Self::GroupSelectSlot
            | Self::GroupSelectProducer
            | Self::GroupPopReady
            | Self::GroupCompleteOk
            | Self::GroupCompleteErr
            | Self::GroupPopNext
            | Self::GroupTakeErrorSlot
            | Self::GroupReclaimSlot
            | Self::GroupPopCancel
            | Self::GroupCancelAck
            | Self::GroupClose
            | Self::GroupCancelAll
            | Self::GroupQuery
            | Self::GroupReownHandle
            | Self::CoopYield
            | Self::CoopTurnBudget
            | Self::CoopBudgetSync
            | Self::CoopSetConfig
            | Self::CoopGetConfig
            | Self::BlockingSetConfig
            | Self::BlockingGetConfig
            | Self::BlockingShutdown
            | Self::BlockingQuery
            | Self::BlockingRun => Core,

            Self::FileOpen
            | Self::FileCreate
            | Self::FileRead
            | Self::FileReadAsync
            | Self::FileWrite
            | Self::FileSize
            | Self::FileClose
            | Self::FileExists
            | Self::FileIsFile
            | Self::FileIsDir
            | Self::FileMkdir
            | Self::FileMkdirAll
            | Self::FileRemoveFile
            | Self::FileRemoveDir
            | Self::FileRename
            | Self::FileAppend
            | Self::FileReadDir
            | Self::FileTarget
            | Self::FileSeek
            | Self::FileOpenWith
            | Self::FileOffset
            | Self::FileReadAt
            | Self::FileWriteAt
            | Self::FileSyncAll
            | Self::FileSyncData
            | Self::FileSetLen
            | Self::FileMetadata
            | Self::FileSymlinkMetadata
            | Self::FileHandleMetadata
            | Self::FileIsSymlink
            | Self::FileSymlink
            | Self::FileHardLink
            | Self::FileReadLink
            | Self::FileCanonicalize
            | Self::FileCopy
            | Self::FileRemoveDirAll
            | Self::DirOpen
            | Self::DirNext
            | Self::DirClose
            | Self::DirIdentity
            | Self::DirOpenBounded
            | Self::TempCreate
            | Self::TempPersist
            | Self::FileLock
            | Self::FileTryLock
            | Self::FileUnlock
            | Self::FileReadv
            | Self::FileWritev
            | Self::MmapOpen
            | Self::MmapLength
            | Self::MmapClose
            | Self::MmapAddress => Fs,

            Self::NetListen
            | Self::NetConnect
            | Self::NetAccept
            | Self::NetSend
            | Self::NetRecv
            | Self::NetClose
            | Self::NetUdpBind
            | Self::NetTarget
            | Self::NetSendTo
            | Self::NetRecvFrom
            | Self::NetLocal
            | Self::NetPeer
            | Self::NetTimeout
            | Self::NetFault
            | Self::NetListenOpts
            | Self::NetUdpBindOpts
            | Self::NetShutdown
            | Self::NetSetNodelay
            | Self::NetPeek
            | Self::NetResolveHost
            | Self::NetResolve
            | Self::NetSimDns
            | Self::NetScopeId
            | Self::NetUnixListen
            | Self::NetUnixConnect
            | Self::NetJoinV4
            | Self::NetLeaveV4
            | Self::NetJoinV6
            | Self::NetLeaveV6
            | Self::NetMulticastLoopV4
            | Self::NetMulticastLoopV6
            | Self::NetMulticastTtl
            | Self::NetMulticastHops
            | Self::NetMulticastIfV4
            | Self::NetMulticastIfV6
            | Self::NetInterfacesSize
            | Self::NetInterfaces
            | Self::NetReadv
            | Self::NetWritev => Net,

            Self::TlsSystem
            | Self::TlsRoot
            | Self::TlsName
            | Self::TlsConnect
            | Self::TlsSend
            | Self::TlsRecv
            | Self::TlsGroup
            | Self::TlsClose
            | Self::TlsPrepareListener
            | Self::TlsCert
            | Self::TlsCertFile
            | Self::TlsKey
            | Self::TlsKeyFile
            | Self::TlsAccept
            | Self::TlsAcceptRaw
            | Self::TlsHandshake
            | Self::TlsMutualRoot
            | Self::TlsMutualRootFile
            | Self::TlsClientCa
            | Self::TlsClientCaFile
            | Self::TlsPeerIdentitySize
            | Self::TlsPeerIdentity
            | Self::TlsRequireSpiffeUri
            | Self::TlsAddSpiffeUri => Tls,

            Self::ZstdEncode
            | Self::ZstdDecode
            | Self::BrotliEncode
            | Self::BrotliDecode
            | Self::CompressionBudget
            | Self::CompressionUpdate
            | Self::CompressionFinish
            | Self::CompressionAvailable
            | Self::CompressionClose
            | Self::CompressionRead
            | Self::CompressionFlush => Compress,

            // Secret handles are plain zeroizing storage with a constant-time compare. They
            // live here, the lightest crypto subsystem, so they never pull in AEAD or signatures.
            Self::Sha256Init
            | Self::Sha256Update
            | Self::Sha256Finalize
            | Self::Sha256Discard
            | Self::Sha384Init
            | Self::Sha384Update
            | Self::Sha384Finalize
            | Self::Sha384Discard
            | Self::Sha512Init
            | Self::Sha512Update
            | Self::Sha512Finalize
            | Self::Sha512Discard
            | Self::HmacKey
            | Self::HmacMessage
            | Self::HmacTag
            | Self::HmacVerify
            | Self::Hmac384Key
            | Self::Hmac384Message
            | Self::Hmac384Tag
            | Self::Hmac384Verify
            | Self::Hmac512Key
            | Self::Hmac512Message
            | Self::Hmac512Tag
            | Self::Hmac512Verify
            | Self::HkdfIkm
            | Self::HkdfPrk
            | Self::HkdfInfo
            | Self::HkdfOutput
            | Self::Hkdf512Ikm
            | Self::Hkdf512Prk
            | Self::Hkdf512Info
            | Self::Hkdf512Output
            | Self::SecretFromBytes
            | Self::SecretGenerate
            | Self::SecretExpose
            | Self::SecretEq
            | Self::SecretClose => CryptoHash,

            // The `Aead*` ops are ChaCha20-Poly1305.
            Self::AeadKey
            | Self::AeadNonce
            | Self::AeadPlaintext
            | Self::AeadCiphertext
            | Self::AeadAad
            | Self::AeadOutput
            | Self::AesGcmKey
            | Self::AesGcmNonce
            | Self::AesGcmPlaintext
            | Self::AesGcmCiphertext
            | Self::AesGcmAad
            | Self::AesGcmOutput => CryptoAead,

            // Lowering emits `CryptoClearPending` only on the X25519 key-agreement failure path.
            Self::Ed25519Generate
            | Self::Ed25519FromSeed
            | Self::Ed25519PublicKey
            | Self::Ed25519SignMsg
            | Self::Ed25519SignOut
            | Self::Ed25519Close
            | Self::Ed25519VerifyKey
            | Self::Ed25519VerifyMsg
            | Self::Ed25519VerifySig
            | Self::EcdsaP256Generate
            | Self::EcdsaP256FromBytes
            | Self::EcdsaP256PublicKey
            | Self::EcdsaP256SignMsg
            | Self::EcdsaP256SignOut
            | Self::EcdsaP256Close
            | Self::EcdsaP256VerifyKey
            | Self::EcdsaP256VerifyMsg
            | Self::EcdsaP256VerifySig
            | Self::EcdsaP384Generate
            | Self::EcdsaP384FromBytes
            | Self::EcdsaP384PublicKey
            | Self::EcdsaP384SignMsg
            | Self::EcdsaP384SignOut
            | Self::EcdsaP384Close
            | Self::EcdsaP384VerifyKey
            | Self::EcdsaP384VerifyMsg
            | Self::EcdsaP384VerifySig
            | Self::MlDsa65Generate
            | Self::MlDsa65FromSeed
            | Self::MlDsa65PublicKey
            | Self::MlDsa65SignMsg
            | Self::MlDsa65SignOut
            | Self::MlDsa65Close
            | Self::MlDsa65VerifyKey
            | Self::MlDsa65VerifyMsg
            | Self::MlDsa65VerifySig
            | Self::MlDsa87Generate
            | Self::MlDsa87FromSeed
            | Self::MlDsa87PublicKey
            | Self::MlDsa87SignMsg
            | Self::MlDsa87SignOut
            | Self::MlDsa87Close
            | Self::MlDsa87VerifyKey
            | Self::MlDsa87VerifyMsg
            | Self::MlDsa87VerifySig
            | Self::X25519Generate
            | Self::X25519FromBytes
            | Self::X25519PublicKey
            | Self::X25519DhPeer
            | Self::X25519DhOut
            | Self::X25519Close
            | Self::CryptoClearPending
            | Self::Argon2Password
            | Self::Argon2Salt
            | Self::Argon2Params
            | Self::Argon2Output => CryptoSig,

            Self::ProcessBegin
            | Self::ProcessArg
            | Self::ProcessEnvKey
            | Self::ProcessEnvValue
            | Self::ProcessEnvRemove
            | Self::ProcessEnvClear
            | Self::ProcessCwd
            | Self::ProcessSpawn
            | Self::ProcessId
            | Self::ProcessExit
            | Self::ProcessChildId
            | Self::ProcessWait
            | Self::ProcessTryWait
            | Self::ProcessKill
            | Self::ProcessTakeStdin
            | Self::ProcessTakeStdout
            | Self::ProcessTakeStderr
            | Self::ProcessPipeRead
            | Self::ProcessPipeWrite
            | Self::ProcessPipeClose
            | Self::ProcessCapture
            | Self::ProcessCaptureStderrLen => Process,

            Self::ThreadSupported
            | Self::ThreadAtomicNew
            | Self::ThreadAtomicLoad
            | Self::ThreadAtomicStore
            | Self::ThreadAtomicSwap
            | Self::ThreadAtomicAdd
            | Self::ThreadAtomicCas
            | Self::ThreadMutexNew
            | Self::ThreadRwNew
            | Self::ThreadLockRead
            | Self::ThreadLockWrite
            | Self::ThreadUnlock
            | Self::ThreadValueGet
            | Self::ThreadValueSet
            | Self::ThreadSemaphoreNew
            | Self::ThreadAcquire
            | Self::ThreadTryAcquire
            | Self::ThreadRelease
            | Self::ThreadBarrierNew
            | Self::ThreadWait
            | Self::ThreadYield
            | Self::ExecutorNew
            | Self::ExecutorWarmUp
            | Self::ExecutorShutdown
            | Self::ExecutorQuery
            | Self::ExecutorGroupAttach
            | Self::ExecutorGroupPoll
            | Self::ExecutorGroupCancel => Thread,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_op_maps_to_a_subsystem() {
        for op in Op::ALL {
            assert_eq!(
                Op::from_i64(*op as i64).map(Op::subsystem),
                Some(op.subsystem()),
                "{op:?}"
            );
        }
        // Sweeping the whole discriminant range decodes each variant exactly once.
        let last = Op::ALL.iter().map(|op| *op as i64).max().unwrap();
        let decoded: Vec<Op> = (0..=last).filter_map(Op::from_i64).collect();
        assert_eq!(decoded.len(), Op::ALL.len());
        assert!(decoded.iter().all(|op| Op::ALL.contains(op)));
        assert_eq!(Op::from_i64(-1), None);
        assert_eq!(Op::from_i64(last + 1), None);
    }

    #[test]
    fn subsystem_symbols_round_trip() {
        for s in Subsystem::ALL {
            assert_eq!(Subsystem::from_symbol(s.input_symbol()), Some((s, false)));
            assert_eq!(Subsystem::from_symbol(s.output_symbol()), Some((s, true)));
        }
        assert_eq!(Subsystem::from_symbol("trout_rt_release_files"), None);
    }

    #[test]
    fn subsystems_admit_only_their_own_ops() {
        for op in Op::ALL {
            for s in Subsystem::ALL {
                assert_eq!(s.admits(*op as i64), op.subsystem() == s, "{op:?} {s:?}");
            }
        }
        assert!(Subsystem::Core.admits(-7));
        assert!(Subsystem::Fs.admits(99_999));
    }

    #[test]
    fn op_families_land_in_the_spec_subsystems() {
        for (op, s) in [
            (Op::Zeroize, Subsystem::Core),
            (Op::ScopeBegin, Subsystem::Core),
            (Op::MmapAddress, Subsystem::Fs),
            (Op::FileReadv, Subsystem::Fs),
            (Op::NetWritev, Subsystem::Net),
            (Op::TlsAccept, Subsystem::Tls),
            (Op::CompressionRead, Subsystem::Compress),
            (Op::Sha256Init, Subsystem::CryptoHash),
            (Op::Hkdf512Output, Subsystem::CryptoHash),
            (Op::AeadOutput, Subsystem::CryptoAead),
            (Op::AesGcmKey, Subsystem::CryptoAead),
            (Op::Argon2Output, Subsystem::CryptoSig),
            (Op::X25519DhOut, Subsystem::CryptoSig),
            (Op::ProcessPipeRead, Subsystem::Process),
            (Op::ThreadYield, Subsystem::Thread),
        ] {
            assert_eq!(op.subsystem(), s, "{op:?}");
        }
        // Routing must agree with the runtime's own per-family decoders.
        for op in Op::ALL {
            let code = *op as i64;
            let s = op.subsystem();
            assert_eq!(
                s == Subsystem::Thread,
                crate::threads::operation(code).is_some(),
                "{op:?}"
            );
            assert_eq!(
                s == Subsystem::Process,
                crate::standard_io::processes::operation(code).is_some(),
                "{op:?}"
            );
            assert_eq!(s == Subsystem::Tls, op.is_tls(), "{op:?}");
            if crate::standard_io::vectored::operation(code).is_some() {
                assert!(matches!(s, Subsystem::Fs | Subsystem::Net), "{op:?}");
            }
        }
    }
}
