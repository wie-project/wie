//! The guest DLLs WIE runs on: Wine's PE builds of the C and C++ runtimes.
//!
//! They are not part of the binary. The host fetches the ones a program needs
//! into a per-user cache ([`guest_dll_cache_dir`]), checked against the pins in
//! [`GUEST_DLLS`], and every session seeds the cached set into its bottle's
//! `System32`. This module owns the pins, the cache and the seeding; the
//! download itself is host code and lives in the CLI.
//!
//! `WIE_GUEST_DLLS=<dir>` replaces the cache with the DLLs of `<dir>`.

use sha2::{Digest as _, Sha256};
use std::io::Read as _;
use std::path::{Path, PathBuf};

/// One pinned guest DLL: the exact bytes the release publishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestDll {
    /// File name, lowercase (`ucrtbase.dll`).
    pub name: &'static str,
    /// Size in bytes; also what download progress is measured against.
    pub size: u64,
    /// SHA-256 of the file, lowercase hex.
    pub sha256: &'static str,
    /// The other pinned DLLs its import table names, so a program's whole
    /// closure is known before anything is downloaded.
    pub deps: &'static [&'static str],
}

/// The release the DLLs are published under. The cache is keyed by it, so a
/// new pin set never mixes with an old one.
pub const GUEST_DLL_RELEASE: &str = "guest-dlls-wine-11.0";

const DEFAULT_BASE_URL: &str = "https://github.com/wie-project/wie/releases/download";

/// Wine 11.0 (`wine-stable-amd64_11.0.0.0~bookworm-1`), stripped with
/// `--strip-debug` by `./scripts/fetch.sh wine`. LGPL-2.1-or-later, see
/// THIRD_PARTY.md. `./scripts/guest-dll-pins.sh` prints these rows from a
/// `guest-dlls/wine` folder; the release must carry those exact bytes.
pub const GUEST_DLLS: &[GuestDll] = &[
    dll(
        "atl.dll",
        455990,
        "3897cb3a8d796222f9bbf4fad0a86578552b29b11773d20eda483e9446a6051e",
        &["ole32.dll", "oleaut32.dll", "shlwapi.dll", "ucrtbase.dll"],
    ),
    dll(
        "atl100.dll",
        440193,
        "9bae039261b15d98c5cbea2e33eaa1de1566b0c1e068450b8842b0b65b55a8cd",
        &["ole32.dll", "oleaut32.dll", "shlwapi.dll", "ucrtbase.dll"],
    ),
    dll(
        "atl110.dll",
        440193,
        "d370b7687b066c4ca6a95688e1de563975b946aa19af6f327f0bbb71746538a1",
        &["ole32.dll", "oleaut32.dll", "shlwapi.dll", "ucrtbase.dll"],
    ),
    dll(
        "atl80.dll",
        445841,
        "79808cff3fd016ade4bb09c30bdceff4921e0d88ec6b03ed40f1ab0119ffc568",
        &["ole32.dll", "oleaut32.dll", "shlwapi.dll", "ucrtbase.dll"],
    ),
    dll(
        "atl90.dll",
        444289,
        "417be094a663a135438e25785776c5bac51e70c4d9014c9d2e46cf08239c67b3",
        &["ole32.dll", "oleaut32.dll", "shlwapi.dll", "ucrtbase.dll"],
    ),
    dll(
        "avifil32.dll",
        582442,
        "e80871c04e55e472a2f621e2d94a0f2e0a03533ff3377eb17e8e83e248f8f9de",
        &[
            "msacm32.dll",
            "msvfw32.dll",
            "ole32.dll",
            "rpcrt4.dll",
            "ucrtbase.dll",
        ],
    ),
    dll(
        "bcrypt.dll",
        157145,
        "5cfaa146f7f0f22e95c2f2ff225c791d815892708d6c3b63bd96ac3d2d0e6ead",
        &["ucrtbase.dll"],
    ),
    dll(
        "bcryptprimitives.dll",
        41321,
        "52c6110e579627bd1fe095a4b66143d0ba57ed37d7409340c4815341c00cd340",
        &[],
    ),
    dll(
        "cabinet.dll",
        166405,
        "da6cb0f581a7ce665f51d0096accf804adc6822a2c66365bbc9b42ee18b9c05b",
        &["ucrtbase.dll"],
    ),
    dll(
        "combase.dll",
        736280,
        "adb100777221f9b9558b6bebcd8f3337ce374d817262d64bd7c1db2b94b96d4d",
        &["ole32.dll", "rpcrt4.dll", "ucrtbase.dll"],
    ),
    dll(
        "comctl32.dll",
        1631344,
        "97d90c494f67ec565158b2e679645f57638b3626493cd523cd220daed39a0890",
        &["ucrtbase.dll"],
    ),
    dll(
        "comdlg32.dll",
        1459448,
        "a53d063765b639322908a2710a07d3bade127da8eb3f7a4185449ac20c0b8e92",
        &["comctl32.dll", "shell32.dll", "shlwapi.dll", "ucrtbase.dll"],
    ),
    dll(
        "coml2.dll",
        333606,
        "821578b5fefebfeea14e02e4bde0823784197001943d57cbc7eab409ba4b05e7",
        &["ucrtbase.dll"],
    ),
    dll(
        "concrt140.dll",
        309962,
        "201e05793d04d63d6bbba2acd968e5355d9ab21660a3cef6cd59c8ae6266d6f2",
        &["ucrtbase.dll"],
    ),
    dll(
        "credui.dll",
        208221,
        "d0f0b59747f1d2a4f231c0df7b4b04e6f3d63825778025953fd44175ebfb02aa",
        &["comctl32.dll", "ucrtbase.dll"],
    ),
    dll(
        "crypt32.dll",
        1151533,
        "e880fe69b3b242ac81e345899f39b29eaab8d7dee89e9fd4e7c9443c1666c9ee",
        &["bcrypt.dll", "ucrtbase.dll"],
    ),
    dll(
        "cryptnet.dll",
        172223,
        "a260a1c0fa06abd160a76bf6feffc42dd505f614d4d2d40aeb048639d6c886ee",
        &["crypt32.dll", "ole32.dll", "shell32.dll", "ucrtbase.dll"],
    ),
    dll(
        "cryptui.dll",
        1382364,
        "de410c65cf90ff886f72abd971d6d822350e66b24d255e58797e316571b3bc71",
        &[
            "comctl32.dll",
            "comdlg32.dll",
            "crypt32.dll",
            "ole32.dll",
            "ucrtbase.dll",
        ],
    ),
    dll(
        "dbghelp.dll",
        752728,
        "aa83a790c6ebfc8b09ae70a0e5252ce492ee5ec56c35e7b76646b6697631bb16",
        &["ucrtbase.dll"],
    ),
    dll(
        "dwmapi.dll",
        86686,
        "63a6549beb890ef44b89dac12dd0768f92f0ad962cb335c434d00e92123ab3de",
        &["ucrtbase.dll"],
    ),
    dll(
        "gdiplus.dll",
        864320,
        "f79cb23c41f7842f99c04699d7b6eee030890fcefd776ef5d12a9e2d11b0d1ef",
        &["ole32.dll", "oleaut32.dll", "shlwapi.dll", "ucrtbase.dll"],
    ),
    dll(
        "hid.dll",
        95591,
        "0c99fd0bc74fcb2dcdce3f6605f65dc25018756c8055b903e718f4ad11c76df7",
        &["ucrtbase.dll"],
    ),
    dll(
        "hlink.dll",
        405108,
        "4645d3db19153693c1b16e25ec4cc9cbdfce8c064e0e642bc907bfff2b9ce170",
        &["ole32.dll", "shell32.dll", "ucrtbase.dll"],
    ),
    dll(
        "imagehlp.dll",
        136459,
        "e8dca8ccd96b6bf9b926f4969f185de18405dee1c52dddb8cf4fcadd83044462",
        &["ucrtbase.dll"],
    ),
    dll(
        "jscript.dll",
        1097789,
        "7580c7492acc9209fea6fa46f4ac21070c4c125533d7402503fe662b2392286d",
        &["ole32.dll", "oleaut32.dll", "ucrtbase.dll"],
    ),
    dll(
        "lz32.dll",
        12288,
        "17afb76524478d932d348e44b88914599d2d301e05ed24d2e33e3e108738a5e6",
        &[],
    ),
    dll(
        "mlang.dll",
        453882,
        "44e60055ce6243923640d2389b10cba804c267deff6886094b70c66a7789ce8f",
        &["ucrtbase.dll"],
    ),
    dll(
        "mpr.dll",
        187613,
        "545f4ddad656f1c8924323b1117fd5788d3a85217d9cc519e045f1bf71e56440",
        &["ucrtbase.dll"],
    ),
    dll(
        "msacm32.dll",
        194002,
        "1710f0deaa6a20b4402b0815cdc804dcae9cb12e535ca6817fe47b736523fd6f",
        &["ucrtbase.dll"],
    ),
    dll(
        "msftedit.dll",
        306711,
        "c49582e64a16901c0dc37af5a07a855f3ec3de94633f71200d27fe4fe8168e0a",
        &[],
    ),
    dll(
        "msimg32.dll",
        51383,
        "c58ca76959d421faebd6d66b99c8952908a11a8b928078091831abf8e4d9eb09",
        &["ucrtbase.dll"],
    ),
    dll(
        "msvcp100.dll",
        1637652,
        "0062b9600861a32a8e61570953f15d1e15fc9083196ec4012d719a16cd529ebf",
        &["msvcr100.dll"],
    ),
    dll(
        "msvcp110.dll",
        1684723,
        "31cb16a94308abfd39b200454c65dda76e30dd6edf830922a626958d875614f4",
        &["msvcr110.dll"],
    ),
    dll(
        "msvcp120.dll",
        1676259,
        "3238ebe48e3196224dcfcdac372f7a54705b489d6bc985853f3aacf267c1d24f",
        &["msvcr120.dll"],
    ),
    dll(
        "msvcp140_1.dll",
        64826,
        "c2ab049fe411b98e39660ebc0d4d465450dc71d7e18638a18e374b639ffafebb",
        &["ucrtbase.dll"],
    ),
    dll(
        "msvcp140_2.dll",
        55178,
        "51f2305e3c92a60b9d730234a882ae7d7e3e327f7d66bce9ba9b1de12f680226",
        &["ucrtbase.dll"],
    ),
    dll(
        "msvcp140_atomic_wait.dll",
        75246,
        "68a968473cb0a99878cd47d63e17c9bd10c7b7d33ea42406d152933292c428c3",
        &["msvcp140.dll", "ucrtbase.dll"],
    ),
    dll(
        "msvcp140_codecvt_ids.dll",
        32174,
        "ac72b4e2dd9c9486a35643a3df32350f3d081bc0609ead35d946be91dd5f4fdf",
        &[],
    ),
    dll(
        "msvcp140.dll",
        1719200,
        "82b9745e9db42e808472d08dd65825ff054949a3673659e26b8bf2e215c2eb3f",
        &["ucrtbase.dll", "vcruntime140.dll"],
    ),
    dll(
        "msvcp60.dll",
        1613426,
        "70a9947e72afc783e3e89578b23f13baf9a35ca5d6cc1caed4062699e690a7fe",
        &["msvcrt.dll"],
    ),
    dll(
        "msvcp71.dll",
        1846038,
        "3f7639bdfa9fb3b0ada76f6c780156a252dd05ae7d15b836532bfd2f4230cbe4",
        &["msvcr71.dll"],
    ),
    dll(
        "msvcp80.dll",
        1925128,
        "5618be023ad7b48d5304e65d760251c9d4f5a11191aaddc1e37dd36f7b8faea2",
        &["msvcr80.dll"],
    ),
    dll(
        "msvcp90.dll",
        1925882,
        "0763fe4dfeb59f6ef2a5e6247b92bd33dc21a5c5385804d5f48bd32a3caeadfc",
        &["msvcr90.dll"],
    ),
    dll(
        "msvcr100.dll",
        1296275,
        "67cc2182149eab2df95aba0d03bbf8bc215a15a1172c49f342f2d8fac9eed3b6",
        &[],
    ),
    dll(
        "msvcr110.dll",
        1332434,
        "2333d5f279f1675383af7a0d97216cc751d93f86bbc53af5ff8ccbb3976a8d75",
        &[],
    ),
    dll(
        "msvcr120.dll",
        1444767,
        "30e9bd99918820651ca85d1b524f688380b0686a118d69f31c97aa6acd163318",
        &[],
    ),
    dll(
        "msvcr71.dll",
        984547,
        "6a4da2004d8f30b693844d42a490cc05d6d8539d379b4f583bfc92d7036ab0be",
        &[],
    ),
    dll(
        "msvcr80.dll",
        1117623,
        "744825a5a4dea7ce7b121b07497373c64797d354cce94c837a61cf6a488ee8da",
        &[],
    ),
    dll(
        "msvcr90.dll",
        1116118,
        "9d299717040bb34b48060d879cebc92fdcc0a8382cd8f8867bf6c630f1ea1f0e",
        &[],
    ),
    dll(
        "msvcrt.dll",
        1068441,
        "af4612f2186fdf74cf3d77f45bd4a943b88d5bc731619ad848f5557f9bf371eb",
        &[],
    ),
    dll(
        "msvfw32.dll",
        201984,
        "01dc975845e0fdbcd667d2e3a0ba86fd9e44aae14b34bb014418835cc7ebbdf9",
        &["comctl32.dll", "ucrtbase.dll"],
    ),
    dll(
        "msxml3.dll",
        3468030,
        "6b365213d8763f2fb1d9aab315fefa17d57f18886f4b5f339e1837d373bd5c0a",
        &[
            "ole32.dll",
            "oleaut32.dll",
            "shlwapi.dll",
            "ucrtbase.dll",
            "urlmon.dll",
        ],
    ),
    dll(
        "msxml6.dll",
        145174,
        "562c3469d66bc61efe7d19a5cd4c87b3d95347fe8b60a22cdd6197a1cc3a6da3",
        &[],
    ),
    dll(
        "ncrypt.dll",
        99034,
        "6b80b2aeaadf4d1b2110f722f760b2cf41f4a75a566ecfca49228850efa2f9be",
        &["bcrypt.dll", "ucrtbase.dll"],
    ),
    dll(
        "normaliz.dll",
        8192,
        "47ad639d163009a6a1e14ecbce9371710d6bc4290080df3981f6d0c97f07237f",
        &[],
    ),
    dll(
        "ole32.dll",
        1432036,
        "0f1dbf032c4ebb0e56c8738c08746eb1180b063acf3c143d82b9664043774c32",
        &["combase.dll", "coml2.dll", "rpcrt4.dll", "ucrtbase.dll"],
    ),
    dll(
        "oleacc.dll",
        298803,
        "b4d7f200aa8093f17e30c571cf29fd055ea304b8ba4878b80a88da43645d8eda",
        &["ole32.dll", "oleaut32.dll", "rpcrt4.dll", "ucrtbase.dll"],
    ),
    dll(
        "oleaut32.dll",
        1231121,
        "e08de6112998d6716759978b11b0f29492e93cc58eb2e973e748ee4e683ba710",
        &["ole32.dll", "rpcrt4.dll", "ucrtbase.dll"],
    ),
    dll(
        "oledlg.dll",
        255678,
        "59329690c7f8c83723628510ed41294a1074e7c7900d36edf95dbe5b9ca0edf9",
        &["comdlg32.dll", "ole32.dll", "ucrtbase.dll"],
    ),
    dll(
        "olepro32.dll",
        77590,
        "a55a81c5ca350e618371a20c1ef42f67cbb9c201cda00c64d11d666fbb30d6b9",
        &["ucrtbase.dll"],
    ),
    dll(
        "pdh.dll",
        130150,
        "f99049616024243884cb96e87515da1b22fce0b8ceb2896f791ba8a382190797",
        &["ucrtbase.dll"],
    ),
    dll(
        "powrprof.dll",
        74358,
        "b2aa5018da94ce4ce1e77afda66b24a55a3f64d6ad6007faaf52624379a78652",
        &["ucrtbase.dll"],
    ),
    dll(
        "propsys.dll",
        451242,
        "144b70e22f5933353d8194024c238a0be62e6c575be4c867299835cad52f3532",
        &["ole32.dll", "oleaut32.dll", "ucrtbase.dll"],
    ),
    dll(
        "psapi.dll",
        55866,
        "242d7a4f1a43dfd9a85193ead44543da3e8389dd65a0dd8f3fe7ed270cb02aa4",
        &[],
    ),
    dll(
        "riched20.dll",
        948688,
        "6ad34a0f47df11d4d59fc2fc74072d73a9cb7b03d9e968d57d56b79200ad732c",
        &["ole32.dll", "oleaut32.dll", "ucrtbase.dll"],
    ),
    dll(
        "rpcrt4.dll",
        1137446,
        "ca75126d81fd501c7a73b8204472f083b69a262434b9f3c7d764b1a5e464608a",
        &["ucrtbase.dll"],
    ),
    dll(
        "rsaenh.dll",
        381514,
        "110819395671834fbae91fb5c86c95ce8171fb0ae37b09026fa4bafb1e1a1a08",
        &["crypt32.dll", "ucrtbase.dll"],
    ),
    dll(
        "rstrtmgr.dll",
        63582,
        "a5dd1736640d8a95775e85df775c8ac89d79f430e5c1b71fe86948456b6fd072",
        &["ucrtbase.dll"],
    ),
    dll(
        "scrrun.dll",
        516702,
        "4f85bf3b14cf1f58784e1594683500dafd130a988dfbc5d2b6259543ea675209",
        &["oleaut32.dll", "ucrtbase.dll", "version.dll"],
    ),
    dll(
        "setupapi.dll",
        980080,
        "306401dfc44f3bf7db0a3c4292100a4b1ede2a6ae83803ecb4a0c3b6feab5106",
        &["rpcrt4.dll", "ucrtbase.dll"],
    ),
    dll(
        "shcore.dll",
        183960,
        "09e7b522c0c0fc451d4f1db004e629126412bf00d6afc2c3cc005782d98d6583",
        &["ucrtbase.dll"],
    ),
    dll(
        "shell32.dll",
        10541327,
        "e8c673d07d1d1c41fddd6f3854290ceef5589bc2be7bc6c7ae32da65a69031f5",
        &["shlwapi.dll", "ucrtbase.dll"],
    ),
    dll(
        "shlwapi.dll",
        819658,
        "84ff72f423b943afa1e42b771e31ccf1936025b142949b29b4d56df486593312",
        &["shcore.dll", "ucrtbase.dll"],
    ),
    dll(
        "t2embed.dll",
        68354,
        "362259915a9f22a71615848efc9ee6daea32cc850b218a8403618f368997021d",
        &["ucrtbase.dll"],
    ),
    dll(
        "ucrtbase.dll",
        1418926,
        "47c13acd81b3c1d80e0a36c6b295e7f52ac238a31f0ad70b09bc015d4e707ef8",
        &[],
    ),
    dll(
        "urlmon.dll",
        1022623,
        "1ac1c807a545025897bc6da9b5261ed5e886077cc6d239f9a414f6c560473f3e",
        &[
            "ole32.dll",
            "oleaut32.dll",
            "rpcrt4.dll",
            "shell32.dll",
            "shlwapi.dll",
            "ucrtbase.dll",
        ],
    ),
    dll(
        "userenv.dll",
        82718,
        "a9748344cc3eea21e1086dd04fd27ebf15ae2ace252f22441754d6d04d7ea31a",
        &["ucrtbase.dll"],
    ),
    dll(
        "usp10.dll",
        8192,
        "ac9baabcc851bed949321f1586a2fe349ac67f975afeeff45597af5497633cc3",
        &[],
    ),
    dll(
        "uxtheme.dll",
        334388,
        "b990bfc09bef108246d278d9876ed731c061ad773767ea150c72b99230fc5d6e",
        &["ucrtbase.dll"],
    ),
    dll(
        "vbscript.dll",
        619259,
        "a50fa9a2d820d10180c20e65f7d214f461e0e82c3f4842880851a28b1f59783b",
        &["ole32.dll", "oleaut32.dll", "ucrtbase.dll"],
    ),
    dll(
        "vcomp.dll",
        118772,
        "3074e2db18b03f92bb316be581737a249513fc61098b941fdd0e4eb5a8c3fb11",
        &["ucrtbase.dll"],
    ),
    dll(
        "vcomp100.dll",
        118772,
        "5b69b5bc57d92913d7e23e04b1bf83557af95d41f2949b46ea79b93c8b19b0ac",
        &["ucrtbase.dll"],
    ),
    dll(
        "vcomp110.dll",
        118774,
        "fac1262473975a6fae905460146c8c640fc987b582a862aaecfc1b20d7e1e15e",
        &["ucrtbase.dll"],
    ),
    dll(
        "vcomp120.dll",
        118774,
        "02ffd1e905926b52302f3378cd94eea378a663c6f3d151c2c69024b15d47d459",
        &["ucrtbase.dll"],
    ),
    dll(
        "vcomp140.dll",
        118774,
        "4ac4e12739f269e6c45b4ba0adccae55efdf27d5dd66d8d3e232428b5622c7da",
        &["ucrtbase.dll"],
    ),
    dll(
        "vcruntime140_1.dll",
        85602,
        "0b6960a8386921b2708b48b3dc2f4ddc778ff983e7f41b4c0c5e63a3a3615412",
        &["ucrtbase.dll", "vcruntime140.dll"],
    ),
    dll(
        "vcruntime140.dll",
        63871,
        "266673251dc47250607fac304671a7694440d85cececab87a041b3cdd5940074",
        &["ucrtbase.dll"],
    ),
    dll(
        "version.dll",
        76253,
        "cc5eb16249370f21a4d57372b258518386b60aa5b37455d779d64fb5fae5d296",
        &["ucrtbase.dll"],
    ),
    dll(
        "wevtapi.dll",
        68902,
        "45dd6faed5a4536e91bb7206d9df6d1eec9bc91021223ec033fdc17bf912b45c",
        &["ucrtbase.dll"],
    ),
    dll(
        "windowscodecs.dll",
        2375462,
        "99ef6488fb22df5627f6f8452423ab4b5e9116139e2f02723c696dd02d510910",
        &[
            "ole32.dll",
            "oleaut32.dll",
            "propsys.dll",
            "rpcrt4.dll",
            "shlwapi.dll",
            "ucrtbase.dll",
        ],
    ),
    dll(
        "wintrust.dll",
        270257,
        "508ad4071f71c68d3d715456a9f103ab83dbcad4648a90e4411896ee02c9ec23",
        &["crypt32.dll", "ucrtbase.dll"],
    ),
    dll(
        "wtsapi32.dll",
        92332,
        "01c6af2246b986976d44244ed398db098074e75dd9bbb957e7bb5b50921e7b22",
        &["ucrtbase.dll"],
    ),
    dll(
        "xinput1_3.dll",
        112299,
        "06e5ab79c962cdb4fc24c243fb3d5fb8becd2872d159eb0c2ab72dd78fd835a1",
        &["hid.dll", "setupapi.dll", "ucrtbase.dll"],
    ),
    dll(
        "xinput1_4.dll",
        117350,
        "783b380e57f58a94c24fad416fd6339a3af2e427dcb177494964903321efb14a",
        &["hid.dll", "setupapi.dll", "ucrtbase.dll"],
    ),
    dll(
        "xinput9_1_0.dll",
        62001,
        "832f0942cc33f5711038c38e15c4ca0c22efd96c6db3a0058db9e26cefeb382a",
        &["ucrtbase.dll"],
    ),
    dll(
        "xmllite.dll",
        168928,
        "5fb157c6d6a203e45ef07b80c6f810ae7a21219823f5bd5a093c8871649d7e5d",
        &["ucrtbase.dll"],
    ),
];

const fn dll(
    name: &'static str,
    size: u64,
    sha256: &'static str,
    deps: &'static [&'static str],
) -> GuestDll {
    GuestDll {
        name,
        size,
        sha256,
        deps,
    }
}

/// Records which cached set a `System32` holds.
const STAMP_FILE: &str = ".wie-guest-dlls";

/// The directory `WIE_GUEST_DLLS` names, which replaces the cache entirely.
#[must_use]
pub fn guest_dll_override() -> Option<PathBuf> {
    std::env::var_os("WIE_GUEST_DLLS")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

/// Where the pinned DLLs are cached: `~/Library/Caches/WIE/guest-dlls/<release>`.
#[must_use]
pub fn guest_dll_cache_dir() -> PathBuf {
    let base = dirs::cache_dir().unwrap_or_else(|| {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Library")
            .join("Caches")
    });
    base.join("WIE").join("guest-dlls").join(GUEST_DLL_RELEASE)
}

/// The download URL of one pinned DLL. `WIE_GUEST_DLLS_URL` replaces the base
/// (a mirror, or a local server); the release tag stays part of the default.
#[must_use]
pub fn guest_dll_url(dll: &GuestDll) -> String {
    match std::env::var("WIE_GUEST_DLLS_URL") {
        Ok(base) if !base.is_empty() => format!("{}/{}", base.trim_end_matches('/'), dll.name),
        _ => format!("{DEFAULT_BASE_URL}/{GUEST_DLL_RELEASE}/{}", dll.name),
    }
}

/// The pinned DLL an import of `library` loads, if WIE provides it.
///
/// Resolves names the way the loader does: case, path and extension are
/// normalized, and the `api-ms-win-crt-*` sets land on `ucrtbase.dll`.
#[must_use]
pub fn managed_guest_dll(library: &str) -> Option<&'static GuestDll> {
    let normalized = crate::dll_loader::normalize_dll_name(library);
    let name = crate::dll_loader::crt_alias_target(&normalized).unwrap_or(&normalized);
    GUEST_DLLS.iter().find(|dll| dll.name == name)
}

/// The cached copy of `dll`, if a complete one is there.
///
/// Checks the size only: the hash was checked when the file was stored, and
/// this runs on every session start.
#[must_use]
pub fn cached_guest_dll(dll: &GuestDll) -> Option<PathBuf> {
    let path = guest_dll_cache_dir().join(dll.name);
    std::fs::metadata(&path)
        .is_ok_and(|meta| meta.is_file() && meta.len() == dll.size)
        .then_some(path)
}

/// Verify `bytes` against the pin of `dll` and store them in the cache.
pub fn store_guest_dll(dll: &GuestDll, bytes: &[u8]) -> std::io::Result<PathBuf> {
    let got = Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            use std::fmt::Write as _;
            // Writing to a String cannot fail.
            let _ = write!(hex, "{byte:02x}");
            hex
        });
    if u64::try_from(bytes.len()).ok() != Some(dll.size) || got != dll.sha256 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "{} does not match its pin (expected {} bytes, sha256 {}; got {} bytes, sha256 {got})",
                dll.name,
                dll.size,
                dll.sha256,
                bytes.len()
            ),
        ));
    }
    let dir = guest_dll_cache_dir();
    std::fs::create_dir_all(&dir)?;
    let target = dir.join(dll.name);
    install(&target, bytes)?;
    Ok(target)
}

/// Bring the guest DLLs of `system32` up to date.
pub(super) fn seed(system32: &Path) -> std::io::Result<()> {
    match guest_dll_override() {
        Some(dir) => seed_from_dir(&dir, system32),
        None => seed_cached(system32),
    }
}

fn seed_cached(system32: &Path) -> std::io::Result<()> {
    let cached: Vec<(&GuestDll, PathBuf)> = GUEST_DLLS
        .iter()
        .filter_map(|dll| cached_guest_dll(dll).map(|path| (dll, path)))
        .collect();
    // The stamp names every cached DLL by its pin, so a bottle seeded before a
    // later fetch picks the new DLL up, and no file is read to decide.
    let stamp_text: String = cached
        .iter()
        .map(|(dll, _)| format!("{} {}\n", dll.name, dll.sha256))
        .collect();
    let stamp = system32.join(STAMP_FILE);
    let current = std::fs::read_to_string(&stamp).is_ok_and(|found| found == stamp_text)
        && cached
            .iter()
            .all(|(dll, _)| system32.join(dll.name).is_file());
    if current {
        return Ok(());
    }
    for (dll, path) in &cached {
        install_from_file(path, &system32.join(dll.name))?;
    }
    install(&stamp, stamp_text.as_bytes())
}

fn seed_from_dir(source: &Path, system32: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let target = system32.join(entry.file_name());
        if paths_hold_exactly(&target, &entry.path()) {
            continue;
        }
        install_from_file(&entry.path(), &target)?;
    }
    // The next run without the override restores the cached set.
    match std::fs::remove_file(system32.join(STAMP_FILE)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Bytes read per step when checking whether a seeded DLL is unchanged.
const SEED_COMPARE_CHUNK: usize = 64 * 1024;

/// Whether the file at `target` holds exactly the bytes of the file at
/// `source`.
///
/// Compares in fixed chunks, never whole: `system32` holds several 10 MB DLLs,
/// and reading a pair of them into memory to answer one bit would cost what
/// mapping them avoids.
fn paths_hold_exactly(target: &Path, source: &Path) -> bool {
    let (Ok(target), Ok(source)) = (std::fs::File::open(target), std::fs::File::open(source))
    else {
        return false;
    };
    let mut target = std::io::BufReader::new(target);
    let mut source = std::io::BufReader::new(source);
    let mut expected = vec![0_u8; SEED_COMPARE_CHUNK];
    let mut found = vec![0_u8; SEED_COMPARE_CHUNK];
    loop {
        let Ok(read) = source.read(&mut expected) else {
            return false;
        };
        if read == 0 {
            break;
        }
        let (Some(expected), Some(found)) = (expected.get(..read), found.get_mut(..read)) else {
            return false;
        };
        if target.read_exact(found).is_err() || *found != *expected {
            return false;
        }
    }
    // Same bytes so far, and not one more: a longer target still differs.
    let mut probe = [0_u8; 1];
    target.read(&mut probe).is_ok_and(|read| read == 0)
}

/// Write beside the target and rename: another session may be mapping the old
/// file, or another process storing the same one.
fn install(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let staged = target.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&staged, bytes)?;
    std::fs::rename(&staged, target)
}

/// Copy `source` over `target` through the same stage-and-rename, streaming the
/// bytes: a whole-file `Vec` per seeded DLL would leave its pages behind in the
/// malloc zone.
fn install_from_file(source: &Path, target: &Path) -> std::io::Result<()> {
    let staged = target.with_extension(format!("tmp{}", std::process::id()));
    std::fs::copy(source, &staged)?;
    std::fs::rename(&staged, target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_resolve_to_pins_like_the_loader() {
        let name = |library: &str| managed_guest_dll(library).map(|dll| dll.name);
        assert_eq!(name("MSVCRT.dll"), Some("msvcrt.dll"));
        assert_eq!(
            name("api-ms-win-crt-runtime-l1-1-0.dll"),
            Some("ucrtbase.dll")
        );
        assert_eq!(name("ucrtbased.dll"), Some("ucrtbase.dll"));
        assert_eq!(name("VCRUNTIME140_1.dll"), Some("vcruntime140_1.dll"));
        assert_eq!(name("KERNEL32.dll"), None);
        assert_eq!(name("SDL2.dll"), None);
    }

    #[test]
    fn a_pin_mismatch_is_never_stored() {
        let pin = GuestDll {
            name: "wie-test-never-stored.dll",
            size: 3,
            sha256: "0000000000000000000000000000000000000000000000000000000000000000",
            deps: &[],
        };
        let err = store_guest_dll(&pin, b"abc").expect_err("wrong hash must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(!guest_dll_cache_dir().join(pin.name).exists());
    }

    #[test]
    fn a_seeded_dll_compares_equal_only_on_the_same_bytes() {
        let dir = std::env::temp_dir().join(format!("wie-holds-exactly-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("probe.dll");
        let other = dir.join("seed.dll");
        std::fs::write(&path, b"abc").expect("write probe");
        let compare = |bytes: &[u8]| {
            std::fs::write(&other, bytes).expect("write seed");
            paths_hold_exactly(&path, &other)
        };
        assert!(compare(b"abc"));
        assert!(!compare(b"abd"));
        assert!(!compare(b"ab"), "a target with a byte to spare differs");
        assert!(!compare(b"abcd"), "a target that ends early differs");
        assert!(!paths_hold_exactly(&dir.join("absent.dll"), &other));
        assert!(!paths_hold_exactly(&path, &dir.join("absent.dll")));
        // Across the chunk boundary, where a naive prefix compare would stop.
        let big = vec![7_u8; SEED_COMPARE_CHUNK + 5];
        std::fs::write(&path, &big).expect("write big probe");
        assert!(compare(&big));
        assert!(!compare(&big[..SEED_COMPARE_CHUNK]));
        std::fs::remove_dir_all(&dir).expect("clean temp dir");
    }

    #[test]
    fn pins_are_well_formed() {
        for dll in GUEST_DLLS {
            assert_eq!(dll.name, dll.name.to_ascii_lowercase());
            assert_eq!(dll.sha256.len(), 64, "{}", dll.name);
            assert!(dll.sha256.bytes().all(|b| b.is_ascii_hexdigit()));
            for dep in dll.deps {
                assert!(
                    GUEST_DLLS.iter().any(|pin| pin.name == *dep),
                    "{} depends on unpinned {dep}",
                    dll.name
                );
            }
        }
    }
}
