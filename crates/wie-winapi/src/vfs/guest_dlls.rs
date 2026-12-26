//! The guest DLLs WIE runs on: Wine's PE builds of the C and C++ runtimes, its
//! DirectShow filters, ACM codecs and D3D front ends, and its command
//! interpreter.
//!
//! They are not part of the binary. The host fetches the ones a program needs
//! into a per-user cache ([`guest_dll_cache_dir`]), checked against the pins in
//! [`GUEST_DLLS`], and every session seeds the cached set into its bottle's
//! `System32`. This module owns the pins, the cache and the seeding; the
//! download itself is host code and lives in the CLI.
//!
//! `WIE_GUEST_DLLS=<dir>` replaces the cache with the modules of `<dir>`.

use sha2::{Digest as _, Sha256};
use std::io::Read as _;
use std::path::{Path, PathBuf};

/// One pinned guest DLL: the exact bytes the release publishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestDll {
    /// File name, lowercase, with the extension it is imported by: `.dll` for
    /// most, but the ACM codecs (`l3codeca.acm`), the DirectShow filters
    /// (`l3codecx.ax`) and the property sheet (`hhctrl.ocx`) keep their own.
    pub name: &'static str,
    /// Size in bytes; also what download progress is measured against.
    pub size: u64,
    /// SHA-256 of the file, lowercase hex.
    pub sha256: &'static str,
    /// The other pinned DLLs its import table names, so a program's whole
    /// closure is known before anything is downloaded.
    pub deps: &'static [&'static str],
}

impl GuestDll {
    /// Whether this is a program, which no import table names: the command
    /// interpreter and the small tools it is used with.
    #[must_use]
    pub fn is_program(&self) -> bool {
        self.name.ends_with(".exe") || self.name.ends_with(".com")
    }
}

/// The release the DLLs are published under. The cache is keyed by it, so a
/// new pin set never mixes with an old one.
pub const GUEST_DLL_RELEASE: &str = "guest-dlls-wine-11.0";

const DEFAULT_BASE_URL: &str = "https://github.com/wie-project/wie/releases/download";

/// What some of [`GUEST_DLLS`] load at the first call that needs it. Wine's
/// builds list these in no PE directory: they are the DLL names in the files
/// that import `ResolveDelayLoadedAPI`.
const DELAYED_DEPS: &[(&str, &[&str])] = &[
    ("combase.dll", &["oleaut32.dll"]),
    ("comctl32_v6.dll", &["oleacc.dll", "uxtheme.dll"]),
    ("comdlg32.dll", &["ole32.dll"]),
    ("crypt32.dll", &["cryptnet.dll"]),
    ("cryptui.dll", &["urlmon.dll", "wintrust.dll"]),
    ("dbgeng.dll", &["version.dll"]),
    ("devenum.dll", &["msvfw32.dll"]),
    ("gdiplus.dll", &["mlang.dll", "windowscodecs.dll"]),
    ("hlink.dll", &["urlmon.dll"]),
    ("hnetcfg.dll", &["shcore.dll", "xmllite.dll"]),
    ("imagehlp.dll", &["dbghelp.dll"]),
    ("mfplat.dll", &["bcrypt.dll"]),
    ("mlang.dll", &["oleaut32.dll"]),
    ("ole32.dll", &["oleaut32.dll"]),
    (
        "oleaut32.dll",
        &["comctl32.dll", "urlmon.dll", "windowscodecs.dll"],
    ),
    ("quartz.dll", &["ddraw.dll"]),
    ("rpcrt4.dll", &["ole32.dll", "oleaut32.dll"]),
    ("sapi.dll", &["mfplat.dll"]),
    ("sechost.dll", &["rpcrt4.dll"]),
    (
        "setupapi.dll",
        &[
            "cabinet.dll",
            "comdlg32.dll",
            "ole32.dll",
            "shell32.dll",
            "wintrust.dll",
        ],
    ),
    ("shcore.dll", &["ole32.dll"]),
    ("shdocvw.dll", &["ole32.dll", "oleaut32.dll", "shell32.dll"]),
    (
        "shell32.dll",
        &[
            "comctl32.dll",
            "comdlg32.dll",
            "gdiplus.dll",
            "ole32.dll",
            "oleaut32.dll",
            "shdocvw.dll",
            "version.dll",
        ],
    ),
    (
        "shlwapi.dll",
        &[
            "comdlg32.dll",
            "mlang.dll",
            "mpr.dll",
            "ole32.dll",
            "oleaut32.dll",
            "shell32.dll",
            "urlmon.dll",
        ],
    ),
    ("urlmon.dll", &["advpack.dll", "cabinet.dll"]),
    ("uxtheme.dll", &["msimg32.dll"]),
    ("wintrust.dll", &["cryptui.dll", "imagehlp.dll"]),
];

/// Wine 11.0 (`wine-stable-amd64_11.0.0.0~bookworm-1`), stripped with
/// `--strip-debug` by `./scripts/fetch.sh wine`. LGPL-2.1-or-later, see
/// THIRD_PARTY.md. `./scripts/guest-dll-pins.sh` prints these rows from a
/// `guest-dlls/wine` folder; the release must carry those exact bytes.
pub const GUEST_DLLS: &[GuestDll] = &[
    dll(
        "aclui.dll",
        92269,
        "7e2ddbb4cafe29cb57e9362f161bb116dc40c9c4bc72eb6a1b61c39fc46eb70d",
        &["comctl32.dll", "ucrtbase.dll"],
    ),
    dll(
        "activeds.dll",
        372806,
        "730db915e998520bbb1401404f2f7cccf4cf9eec9e83afb4ce7bb0ec5140f20a",
        &["ole32.dll", "oleaut32.dll", "ucrtbase.dll"],
    ),
    dll(
        "actxprxy.dll",
        531492,
        "a6cbf17ebf85722a943e5d7f3cc0d3143aa09c44d7ed6b53ae1b3029469e5ba7",
        &["ole32.dll", "oleaut32.dll", "rpcrt4.dll", "ucrtbase.dll"],
    ),
    dll(
        "adsldpc.dll",
        83195,
        "5c1e3c990479b181de4022e54fc7fa06989745c6b1281ba0ddad5280bd6d9476",
        &[],
    ),
    dll(
        "advpack.dll",
        151196,
        "ebf7f13365a2f2081f31d2050e6b7d3f534af0d9f8eb7a593b9d5f2a77477f9b",
        &["ole32.dll", "setupapi.dll", "ucrtbase.dll", "version.dll"],
    ),
    dll(
        "amsi.dll",
        68810,
        "9038af1b2aa7e2445aaba054e3bdca64f2a76f733ce16b1c7bbd659de200e07c",
        &["ucrtbase.dll"],
    ),
    dll(
        "amstream.dll",
        540814,
        "09e66a6fc00386dd85d0c25e6294339f1758cee8017bc10c90d7bf17608e1bb3",
        &["ddraw.dll", "msvcrt.dll", "ole32.dll"],
    ),
    dll(
        "apphelp.dll",
        101762,
        "8e03a665212d521865ba87fe855aa373b9027dca850bfd8a20f0269cfd9c649b",
        &["ucrtbase.dll"],
    ),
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
        "attrib.exe",
        104901,
        "b726408cd558840e9cb70484805aec2e362ab900406dd26b7bad646de0e090bd",
        &["ucrtbase.dll"],
    ),
    dll(
        "authz.dll",
        67080,
        "6d287c06a8bffb71b8b626bf2501dd7cbd61d0d07c865517e22475d09473425f",
        &["ucrtbase.dll"],
    ),
    dll(
        "avicap32.dll",
        62778,
        "fded4683a425fa1e296146db45bd63ce73aa8af422a3504e42078c3265bab22c",
        &["ucrtbase.dll"],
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
        "chcp.com",
        71439,
        "91ec00acee1f0763178edfc6d3f4f81ddec87148d6fb00249790ebd39fbff214",
        &["ucrtbase.dll"],
    ),
    dll(
        "clusapi.dll",
        78238,
        "d71d59c4b1bef1f60ccd9bd62437bb802caae4ce89fd566b7fef227f6996394d",
        &["ucrtbase.dll"],
    ),
    dll(
        "cmd.exe",
        1114278,
        "f9b8ddf75f0536de4d3c040f51b0a701b811a5e99b71ff3524766c29657ea91d",
        &["shell32.dll", "ucrtbase.dll"],
    ),
    dll(
        "combase.dll",
        736280,
        "adb100777221f9b9558b6bebcd8f3337ce374d817262d64bd7c1db2b94b96d4d",
        &["ole32.dll", "rpcrt4.dll", "ucrtbase.dll"],
    ),
    dll(
        "comcat.dll",
        50966,
        "0b6d05bb42cbf7c62ac54f303bbe6f0874353509ae027ce51fac2e4bf2ad25c9",
        &[],
    ),
    dll(
        "comctl32.dll",
        1631344,
        "97d90c494f67ec565158b2e679645f57638b3626493cd523cd220daed39a0890",
        &["ucrtbase.dll"],
    ),
    dll(
        "comctl32_v6.dll",
        1925014,
        "61eb13fa1ef408fcf06986b36db0c5abc6b561869d2c51e183292bda1d6ddf66",
        &["oleaut32.dll", "ucrtbase.dll"],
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
        "compstui.dll",
        80100,
        "d19326738f2fb057c94256c553edf3623d34386275077939d10e0012cfde007c",
        &["comctl32.dll", "ucrtbase.dll"],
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
        "crtdll.dll",
        953107,
        "a804e66c96793102dbd5ae41a8bdecef1e48be95d97b89c4d7da944cca74757f",
        &[],
    ),
    dll(
        "crypt32.dll",
        1151533,
        "e880fe69b3b242ac81e345899f39b29eaab8d7dee89e9fd4e7c9443c1666c9ee",
        &["bcrypt.dll", "ucrtbase.dll"],
    ),
    dll(
        "cryptbase.dll",
        65164,
        "3d9b9ba3a174c5afaa970c7ebaf6e79e1998a0b73795e1f269dd04bb82e80615",
        &["ucrtbase.dll"],
    ),
    dll(
        "cryptdll.dll",
        46174,
        "2cff7c03118ae9b107c3ea189253d4458a87097f0b42531f90acf8e2294d8bc6",
        &[],
    ),
    dll(
        "cryptext.dll",
        73889,
        "6b248ddf0ab6d0b61d6dc7efbe07ef41ac75fb7fad6331719ec6925beb662570",
        &["crypt32.dll", "cryptui.dll", "ucrtbase.dll"],
    ),
    dll(
        "cryptnet.dll",
        172223,
        "a260a1c0fa06abd160a76bf6feffc42dd505f614d4d2d40aeb048639d6c886ee",
        &["crypt32.dll", "ole32.dll", "shell32.dll", "ucrtbase.dll"],
    ),
    dll(
        "cryptsp.dll",
        89031,
        "6af5014f006143d1a13efdb79e6a349796391ce5f15c684754e0f0ee30a2b622",
        &["ucrtbase.dll"],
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
        "cryptxml.dll",
        64264,
        "d6b84ef30287953c363c66c51d0104cf4ccda7201fd494307a64b3866730c3ee",
        &["ucrtbase.dll"],
    ),
    dll(
        "d3d8.dll",
        328182,
        "e27e45a3795c12403d7b03f5cf0693d430c20d6ea7df13ccb3fbbf6437e78f83",
        &["ucrtbase.dll", "wined3d.dll"],
    ),
    dll(
        "d3d8thk.dll",
        55113,
        "2f8b3d99536cfe31b9ae54eef952d541988973e66f67b4967b62bdb80c5ae345",
        &[],
    ),
    dll(
        "d3dcompiler_47.dll",
        332222,
        "0a80438391a198ea18827a66c001b5b58bd621656cb4a769cb7d0f66c55f64fd",
        &["ucrtbase.dll", "wined3d.dll"],
    ),
    dll(
        "d3drm.dll",
        646011,
        "2be6f0deb2cd5b9a9928e1dbc3a97cf81b377db6ce860900b7e21140c33eb491",
        &["d3dxof.dll", "ddraw.dll", "ucrtbase.dll"],
    ),
    dll(
        "d3dxof.dll",
        409665,
        "73514e73fc8d66ebb05f54d5b3ed84f585d8a96fdb1ff9289dc4884ccb5dfce3",
        &["ucrtbase.dll"],
    ),
    dll(
        "dbgeng.dll",
        319762,
        "cc6cc0adbebe919035b65a9139a8755ebc6ba793f676504bba5e7c1042fd4631",
        &["ucrtbase.dll"],
    ),
    dll(
        "dbghelp.dll",
        752728,
        "aa83a790c6ebfc8b09ae70a0e5252ce492ee5ec56c35e7b76646b6697631bb16",
        &["ucrtbase.dll"],
    ),
    dll(
        "ddraw.dll",
        975726,
        "7d6d0498106cefba8edc8678edcae47ac9825c72571f206f515f074f5e179bc1",
        &["ucrtbase.dll", "wined3d.dll"],
    ),
    dll(
        "ddrawex.dll",
        445830,
        "fde02b14a8b08fbbe432548c5e602c5f4da096a4cc7a3cecbd1fb14e3de321a4",
        &["ddraw.dll", "ucrtbase.dll"],
    ),
    dll(
        "devenum.dll",
        435267,
        "a1a5e6ccc996ea845132a5e0caf26fe196be5dc705fd4107c8629722593be981",
        &[
            "avicap32.dll",
            "msdmo.dll",
            "ole32.dll",
            "oleaut32.dll",
            "ucrtbase.dll",
        ],
    ),
    dll(
        "dhcpcsvc.dll",
        72240,
        "05da861fd56956866b92e281559c7282b7890b6aa2c3aefcdc2e6895d894506c",
        &["ucrtbase.dll"],
    ),
    dll(
        "dhcpcsvc6.dll",
        47324,
        "8f9b8d85128ebfbc5ef66e031d83e34dc9f82dc77faeb00f9897ee063324afee",
        &[],
    ),
    dll(
        "dispex.dll",
        341310,
        "c0de2a85abc097c6b9b915892669098320d73aca89f05de4408d2fe80ea1e263",
        &["ole32.dll", "oleaut32.dll", "rpcrt4.dll", "ucrtbase.dll"],
    ),
    dll(
        "dmband.dll",
        152233,
        "9240ed001ca5454bcef8b4c4f9d18752602a65fe04ff970f5bfe6bc1f8928d98",
        &["ole32.dll", "ucrtbase.dll"],
    ),
    dll(
        "dmcompos.dll",
        406262,
        "9b37694e77b205de5b86c57576e91042e92933f41364924bde61e00236a3eed1",
        &["ucrtbase.dll"],
    ),
    dll(
        "dmime.dll",
        651225,
        "ff909bfe50a4f2d369f377ec304235fab9db4e6f4aaa34e47a63cd2b3e189d47",
        &["ole32.dll", "ucrtbase.dll"],
    ),
    dll(
        "dmloader.dll",
        438195,
        "2e1ea9be7f883cc9ec0fd463959682573ca52957a81ae24cfa6be204e34b0dc6",
        &["ole32.dll", "ucrtbase.dll"],
    ),
    dll(
        "dmscript.dll",
        402045,
        "9462efd963cee367ae83d8d62561c44a33cf51d2d372f27dbdc44d2d9f31056a",
        &["ucrtbase.dll"],
    ),
    dll(
        "dmstyle.dll",
        463252,
        "67a77dbf789a154bd3c9de69414f98145fcb0e70f8a8ae56faeae1054bdd97b7",
        &["ole32.dll", "ucrtbase.dll"],
    ),
    dll(
        "dmsynth.dll",
        931562,
        "4c8050cef28075f8ef29401bedc78ffdeab9b86d5c884de8bfbbb8d76890dad3",
        &["ucrtbase.dll"],
    ),
    dll(
        "dmusic.dll",
        518201,
        "91cf1bfaaf91ed710b21f9f0116856452db8e653978081ee4d1eb8f697fb5494",
        &["ole32.dll", "ucrtbase.dll"],
    ),
    dll(
        "dplay.dll",
        35826,
        "40cb318e391a8cebdf0ab12bf58f3fb4b8b575cdc1d27fcb1ea65f3b3f9c5c62",
        &[],
    ),
    dll(
        "dplayx.dll",
        614857,
        "7c993506f0f4e99df0d49be693917643e1c85507ba21308cded75aa80671b8be",
        &["ole32.dll", "ucrtbase.dll"],
    ),
    dll(
        "dpnet.dll",
        422942,
        "e59c7ead9daf7ef1aee784aac50d813eeae61a68c5c6a9900d12a2f51d9a40e8",
        &["ucrtbase.dll"],
    ),
    dll(
        "dpnhpast.dll",
        65620,
        "71dfb7d55513ff416495d2a5bba3a6847cd79f5e840602744fa68e6807dbdf88",
        &["ucrtbase.dll"],
    ),
    dll(
        "dpnhupnp.dll",
        65834,
        "d7ef05688294980e66edebf62ce4f44f26a1d85f49d8cde97e808c683db5b1c8",
        &["ucrtbase.dll"],
    ),
    dll(
        "dpvoice.dll",
        348382,
        "70c065b669bdfbe828223a1a25bacee9446d2d992198421d39947dde27889bd6",
        &["ucrtbase.dll"],
    ),
    dll(
        "dpwsockx.dll",
        122500,
        "edb579981004907cfb8c3fb0d75d367dc6356551a3524049b8e1b1c815c3e453",
        &["ucrtbase.dll"],
    ),
    dll(
        "dssenh.dll",
        99098,
        "930ed90059f28e6544009110aca2a5a9effc0f701b31f3d175e12e8ec567080b",
        &["bcrypt.dll", "crypt32.dll", "ucrtbase.dll"],
    ),
    dll(
        "dswave.dll",
        384208,
        "12c822df1a6650dd615b9a2697e6894eec086c7b0cf8ae71ba711c6bde31a35b",
        &["ole32.dll", "ucrtbase.dll"],
    ),
    dll(
        "dwmapi.dll",
        86686,
        "63a6549beb890ef44b89dac12dd0768f92f0ad962cb335c434d00e92123ab3de",
        &["ucrtbase.dll"],
    ),
    dll(
        "esent.dll",
        115849,
        "e8319f4a40dbf6063ff4eabd3745280162687189af3585d6898c740785f0dd16",
        &[],
    ),
    dll(
        "faultrep.dll",
        66089,
        "00fe790ac27d21ba54fc3c35713195b365f77436cbf6213b4e31c196de7eacfe",
        &["ucrtbase.dll"],
    ),
    dll(
        "find.exe",
        64361,
        "fe243e4f0c7a653fcd789e5136a11069101cd91d38237b7ac3273aa396c857b3",
        &["ucrtbase.dll"],
    ),
    dll(
        "findstr.exe",
        64214,
        "69235f65f1ac93c4c3f52e2441b1c30a78982dc7edc205f900476440fae71776",
        &["ucrtbase.dll"],
    ),
    dll(
        "fltlib.dll",
        69008,
        "78cd7cb11a3671863c295df8ba5819d06f1ab473f98f0fb4c7a1f3009319eeaf",
        &["ucrtbase.dll"],
    ),
    dll(
        "fontsub.dll",
        56709,
        "d38ff74761d7839ce26c8299b27ecde4e9cabe8eb013945dbef4626f8d4a2d86",
        &["ucrtbase.dll"],
    ),
    dll(
        "fwpuclnt.dll",
        90681,
        "e8ba9e2d1db39f7f4cca3e352bbeac49c2ef8464fd208dd12119385f3c43eecc",
        &["ucrtbase.dll"],
    ),
    dll(
        "gameinput.dll",
        52273,
        "183680cdb0055ae05aeb7ac3e205499228f78fbfc74587be12493a71c5139b71",
        &["ucrtbase.dll"],
    ),
    dll(
        "gdiplus.dll",
        864320,
        "f79cb23c41f7842f99c04699d7b6eee030890fcefd776ef5d12a9e2d11b0d1ef",
        &["ole32.dll", "oleaut32.dll", "shlwapi.dll", "ucrtbase.dll"],
    ),
    dll(
        "glu32.dll",
        227298,
        "a735d3461ae4ececf03ac6f6a69ca46832c46986a5865ea137731f0fe87d14ea",
        &["ucrtbase.dll"],
    ),
    dll(
        "hhctrl.ocx",
        520769,
        "2b4dbc91900397510bc772988916b7a39fdb837e2005495e464b2011408e2836",
        &[
            "comctl32.dll",
            "ole32.dll",
            "oleaut32.dll",
            "shlwapi.dll",
            "ucrtbase.dll",
        ],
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
        "hnetcfg.dll",
        311189,
        "c5109e65241128f0a30a318164f41717ea8e64623097658f3fefa6e12e728c32",
        &["mpr.dll", "oleaut32.dll", "ucrtbase.dll"],
    ),
    dll(
        "hostname.exe",
        56762,
        "90bddce5d254ae3cfef9c1197ba31a09238f5abc13c57d33335244365c1ae329",
        &["ucrtbase.dll"],
    ),
    dll(
        "httpapi.dll",
        88504,
        "3e6d901627b56b01998c3f01efad74f0355f285f698f0db22520e6135549e662",
        &["ucrtbase.dll"],
    ),
    dll(
        "iccvid.dll",
        76717,
        "98f668f60796747d513f3fa17c2133d38a417dbd13b8eb08dfbdef7410288dd9",
        &["ucrtbase.dll"],
    ),
    dll(
        "ieframe.dll",
        986958,
        "af8015c4a3cf67aaf744bb4ba76a65ca71aa8bd6d3a1613319cdb02152825b3a",
        &[
            "comctl32.dll",
            "ole32.dll",
            "oleaut32.dll",
            "shell32.dll",
            "shlwapi.dll",
            "ucrtbase.dll",
            "urlmon.dll",
        ],
    ),
    dll(
        "iertutil.dll",
        92409,
        "ea10e9de3fc66be85c4cd363f9292f1f668b82211d7050bfed17b0966c62f9fd",
        &["combase.dll", "ucrtbase.dll"],
    ),
    dll(
        "imaadp32.acm",
        63720,
        "05398437cc17c4b7f56b76dc901bb74251c2375154e32b5a17956101ac01c6c4",
        &["ucrtbase.dll"],
    ),
    dll(
        "imagehlp.dll",
        136459,
        "e8dca8ccd96b6bf9b926f4969f185de18405dee1c52dddb8cf4fcadd83044462",
        &["ucrtbase.dll"],
    ),
    dll(
        "ir50_32.dll",
        95162,
        "0158fd17f62eb0a18cd1d0db7ccb2a346d6922759932e5e2bc3ef40c4528f2b7",
        &["mfplat.dll", "ucrtbase.dll"],
    ),
    dll(
        "itss.dll",
        418434,
        "ba6835222346a7b2496b5d3a97c0b3aab945d7a45b9597d837172ccf62e3c73e",
        &["ole32.dll", "shlwapi.dll", "ucrtbase.dll", "urlmon.dll"],
    ),
    dll(
        "jscript.dll",
        1097789,
        "7580c7492acc9209fea6fa46f4ac21070c4c125533d7402503fe662b2392286d",
        &["ole32.dll", "oleaut32.dll", "ucrtbase.dll"],
    ),
    dll(
        "jsproxy.dll",
        347208,
        "d41749e6d26da2e4a680c4e5efb4f2979fdfb3d67abb6a4db035f8aeac69d192",
        &["ole32.dll", "oleaut32.dll", "ucrtbase.dll"],
    ),
    dll(
        "ksuser.dll",
        49612,
        "d3cca38836342ef6fca4cbb1f15a0c8ded3d9c1e4b477a41ea14c37f2c1e2b20",
        &[],
    ),
    dll(
        "ktmw32.dll",
        52632,
        "6e3c29512734d6f89209f1f82bfd026558be3c23dc7fe0c651dd07fad4ca7511",
        &[],
    ),
    dll(
        "l3codeca.acm",
        409664,
        "20149dcf89cc5bc9b7389fdb2d6a3157157077024db1c49356798258ff741fc1",
        &["ucrtbase.dll"],
    ),
    dll(
        "l3codecx.ax",
        356840,
        "43c2926b2328c1384df722949465bf851fa239a45b2eedbd6e857e630524ff42",
        &["combase.dll", "ucrtbase.dll"],
    ),
    dll(
        "lz32.dll",
        12288,
        "17afb76524478d932d348e44b88914599d2d301e05ed24d2e33e3e108738a5e6",
        &[],
    ),
    dll(
        "magnification.dll",
        62465,
        "9483166ff3dbf37ef70da25c7ac295749b4f3cc6f62c8155bdf085418c92b8ae",
        &["ucrtbase.dll"],
    ),
    dll(
        "mapi32.dll",
        444404,
        "b94b6e41fe8ab2daff72c99e0afd6e6513ceb0e4158a9ab18c24ad8c07e0f09f",
        &["shlwapi.dll", "ucrtbase.dll"],
    ),
    dll(
        "mciavi32.dll",
        143131,
        "23a39351c8fa25f53a7d6991e6e227fd0285dd29bc6288d1950fdaae6a25334a",
        &["msvfw32.dll", "ucrtbase.dll"],
    ),
    dll(
        "mciqtz32.dll",
        134234,
        "7d4220665f2dbeb92d330f27caad6afa273c9010e97e6c0a41962f55dcb6dd55",
        &["ole32.dll", "ucrtbase.dll"],
    ),
    dll(
        "mfplat.dll",
        773170,
        "c27a231c1fe8dbe0c69bd381dd3884766324961ba1048f689c00e4f47617cbe5",
        &["ole32.dll", "propsys.dll", "rtworkq.dll", "ucrtbase.dll"],
    ),
    dll(
        "mfreadwrite.dll",
        452123,
        "f156fe7222cc398f91ec527f40186f94e121f57f737baa0b4bdee3a2f5f4d8a2",
        &["mfplat.dll", "ole32.dll", "ucrtbase.dll"],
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
        "msadp32.acm",
        63333,
        "c5391f2b05212b444cd24e213888480360b9970bd4662542a47de16352944818",
        &["ucrtbase.dll"],
    ),
    dll(
        "msasn1.dll",
        122267,
        "262b835a08b638350e46c38387713fc65372412ac8e1d6581cb3da666acd5231",
        &["ucrtbase.dll"],
    ),
    dll(
        "mscat32.dll",
        45607,
        "849d842d71cbd0279ed168a65849e275316eefab94029ffc847c576876ec3986",
        &[],
    ),
    dll(
        "mscms.dll",
        631226,
        "9910e2acb56bd2cb6d453b770d4d37a018dc38b053c2e0d33b58a4c97d16b77e",
        &["shlwapi.dll", "ucrtbase.dll"],
    ),
    dll(
        "msctf.dll",
        539426,
        "ee47821f4c8e6fc86d02642da85e75d9c910ee4856d9a3b5c77b207c65bb52d6",
        &["ole32.dll", "oleaut32.dll", "ucrtbase.dll"],
    ),
    dll(
        "msdaps.dll",
        384451,
        "e5980477d18212d42658ecddce8aa6af3eda8495b1d580c4676f6184421cca87",
        &["ole32.dll", "oleaut32.dll", "rpcrt4.dll", "ucrtbase.dll"],
    ),
    dll(
        "msdelta.dll",
        46529,
        "7e729d70c3fdccc2a22397f0d925a79125720d30a703d0bf923be03b17e9e92d",
        &[],
    ),
    dll(
        "msdmo.dll",
        342295,
        "f93ed614354d7ce3ca6b954cef2e4d37e173856787bfa3ccad9608cf3601c99a",
        &["ole32.dll", "ucrtbase.dll"],
    ),
    dll(
        "msftedit.dll",
        306711,
        "c49582e64a16901c0dc37af5a07a855f3ec3de94633f71200d27fe4fe8168e0a",
        &[],
    ),
    dll(
        "msg711.acm",
        59815,
        "eec629b31fa896d34ae757e7571007c837297ff02c8b4d147d2eb1606ad48fc0",
        &["ucrtbase.dll"],
    ),
    dll(
        "msgsm32.acm",
        98669,
        "73b3ba76e124deee4e754c6b724465a6e7ce8b9f5d0a4215985df3f9fe7ce869",
        &["ucrtbase.dll"],
    ),
    dll(
        "mshtml.dll",
        4409357,
        "af27adc54d4b48d5ca1f158d02fb50cd568cd1d48752601d06a6877fe78d7283",
        &[
            "ole32.dll",
            "oleaut32.dll",
            "shell32.dll",
            "shlwapi.dll",
            "ucrtbase.dll",
            "urlmon.dll",
        ],
    ),
    dll(
        "msi.dll",
        1910846,
        "3c47d6bbddd5c5a7a87aec62d6160e0bc8a0427970a229770dc07f5f511f3151",
        &[
            "cabinet.dll",
            "comctl32.dll",
            "crypt32.dll",
            "imagehlp.dll",
            "mspatcha.dll",
            "odbccp32.dll",
            "ole32.dll",
            "oleaut32.dll",
            "rpcrt4.dll",
            "shell32.dll",
            "shlwapi.dll",
            "sxs.dll",
            "ucrtbase.dll",
            "urlmon.dll",
            "version.dll",
            "wintrust.dll",
        ],
    ),
    dll(
        "msimg32.dll",
        51383,
        "c58ca76959d421faebd6d66b99c8952908a11a8b928078091831abf8e4d9eb09",
        &["ucrtbase.dll"],
    ),
    dll(
        "msisip.dll",
        64960,
        "bbb5d310f414144526e1fe4d6beaf7edb5d983a7875034cb3b37702b692b5f2c",
        &["crypt32.dll", "ole32.dll", "ucrtbase.dll"],
    ),
    dll(
        "msls31.dll",
        53034,
        "947696932c2863f9e4c2dd51e06f64c483f095972526fcda5baa12c33aa0b81a",
        &[],
    ),
    dll(
        "mspatcha.dll",
        94065,
        "9d3fc2c392fd2b2780bc260524e35a45451517fff0ad1e7ff6884d58ccc9eeb0",
        &["ucrtbase.dll"],
    ),
    dll(
        "msrle32.dll",
        93161,
        "73157801d2f1f674b2dac83e967fe904f518c00199cf78336e2a94d46fb385c6",
        &["ucrtbase.dll"],
    ),
    dll(
        "mssign32.dll",
        70401,
        "09e30c75f7115d21863752d0c444abe88287abf7493a5646adf3279123cf4f8c",
        &["ucrtbase.dll"],
    ),
    dll(
        "mssip32.dll",
        52091,
        "e58207d10b062b3f27d0c89ab09aeb4c4d1100ea2aa2f55d1fb0fd1220165083",
        &[],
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
        "msvcp140.dll",
        1719200,
        "82b9745e9db42e808472d08dd65825ff054949a3673659e26b8bf2e215c2eb3f",
        &["ucrtbase.dll", "vcruntime140.dll"],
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
        "msvcp60.dll",
        1613426,
        "70a9947e72afc783e3e89578b23f13baf9a35ca5d6cc1caed4062699e690a7fe",
        &["msvcrt.dll"],
    ),
    dll(
        "msvcp70.dll",
        1838825,
        "008e42be92f1c4347359d32a55c888c26a776fb3bb73540399cc9f0a44a0565a",
        &["msvcr70.dll"],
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
        "msvcp_win.dll",
        314411,
        "cdebb576f8599e7c64f4e308d66a1c960497ddbe576208ac4531aea81de55748",
        &[],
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
        "msvcr70.dll",
        979958,
        "368e2664c22d2517f2d86cf92b90660f8a65dbd9fcf9795f7da5287765edbb0c",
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
        "msvcrt20.dll",
        95465,
        "85d168ffe9e1ebeb56a2e512a405b24fdedae0c908f8be8568cbb95edff82544",
        &["msvcrt.dll"],
    ),
    dll(
        "msvcrt40.dll",
        84942,
        "ca0486578665c3015bac8393273c4ead8046cefb8779b92083aeb184151f4f99",
        &[],
    ),
    dll(
        "msvfw32.dll",
        201984,
        "01dc975845e0fdbcd667d2e3a0ba86fd9e44aae14b34bb014418835cc7ebbdf9",
        &["comctl32.dll", "ucrtbase.dll"],
    ),
    dll(
        "msvidc32.dll",
        65960,
        "9cf08c20d43e37aaaa769db71b9e62c27806a0feb1f06d5c36b081246739f508",
        &["ucrtbase.dll"],
    ),
    dll(
        "mswsock.dll",
        68851,
        "1b248d9f08ee429816f1f796404059827782d79369bc52dd4ccf04e3fb9da495",
        &["ucrtbase.dll"],
    ),
    dll(
        "msxml.dll",
        87830,
        "58b75d2b047643a1cf9096cc30b8a33a9d357b2988dd050fad85d38acb7a1b18",
        &[],
    ),
    dll(
        "msxml2.dll",
        83734,
        "266d5ada34062210682bec90a938a51cec8de58ab0cf9c9984a03afc26b619e0",
        &[],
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
        "msxml4.dll",
        149270,
        "36c69ec55f308db7c1a1626eed8603a384150338fb4179e123358d8183e55a38",
        &[],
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
        "netprofm.dll",
        134736,
        "2a84220c306e2d51327caceffcbd1f1c9c014790fd7a03fd942f6db8a9f3788b",
        &["ucrtbase.dll"],
    ),
    dll(
        "netutils.dll",
        63716,
        "ff502e57b5380cc5a6a7bd9938623cc522f7cc6933c6e846ad454ab2c824a60c",
        &["ucrtbase.dll"],
    ),
    dll(
        "ninput.dll",
        64872,
        "ee82fdacb3cba1f51e88ff247afdb7ff980e5bc4a1f6d3246694ef20e42fef19",
        &["ucrtbase.dll"],
    ),
    dll(
        "normaliz.dll",
        8192,
        "47ad639d163009a6a1e14ecbce9371710d6bc4290080df3981f6d0c97f07237f",
        &[],
    ),
    dll(
        "ntdsapi.dll",
        84037,
        "e23f8089dbbe4cb6005fdebb923d3bc29b7ff97ab066da8c7117a477895b9435",
        &["ucrtbase.dll"],
    ),
    dll(
        "odbccp32.dll",
        120465,
        "205ab71485420fa72b44b66f7162272a3759db58f2084388655d1d254c6f97bd",
        &["ucrtbase.dll"],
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
        "oledb32.dll",
        640184,
        "7870f04be06e50c517dccaceb1dcbb43ea33103cd22f390edfe9321f7eb5e36b",
        &["comctl32.dll", "ole32.dll", "oleaut32.dll", "ucrtbase.dll"],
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
        "printui.dll",
        69648,
        "fcffcefa0d04526dce188fc3de463fedbfaea19cc44d3fb5c225d6696f70017d",
        &["shell32.dll", "ucrtbase.dll"],
    ),
    dll(
        "prntvpt.dll",
        132668,
        "9ebe717bde23c86bd26d591f9b106e4505c686b78767d1caf6bf884d805f0319",
        &["ole32.dll", "oleaut32.dll", "ucrtbase.dll"],
    ),
    dll(
        "profapi.dll",
        46557,
        "7015d279635b8d96936160c0ee90dc1f287e201f429e6ac06f05d25fa478e0d2",
        &[],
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
        "qasf.dll",
        528362,
        "a8d285bcc20dbd5a3b3be7461c5c9815ac0d67e1d3ce3e5575076bf690df56b3",
        &["msvcrt.dll", "ole32.dll", "oleaut32.dll", "wmvcore.dll"],
    ),
    dll(
        "qdvd.dll",
        424803,
        "1f9f0538bc125d0c945679346b9bc8358fbe2fafc48535b7eb3d2a91839dcd36",
        &["msvcrt.dll"],
    ),
    dll(
        "qedit.dll",
        566695,
        "9e761fbec595ec76e49ebed2b85ef90c99288846699991098e8f8e49a27dfa85",
        &["msvcrt.dll", "ole32.dll", "oleaut32.dll"],
    ),
    dll(
        "quartz.dll",
        1158449,
        "152fa19dd6b78ca7f1f2cb263bfb4c67386c66ffcae26bec76ee91a5475fece8",
        &[
            "msacm32.dll",
            "msvcrt.dll",
            "msvfw32.dll",
            "ole32.dll",
            "oleaut32.dll",
            "rpcrt4.dll",
        ],
    ),
    dll(
        "rasapi32.dll",
        103406,
        "61e2d9f93ac7da20310bb4875a3a1450646d1a800915224ee7de618a8f9bb183",
        &["ucrtbase.dll"],
    ),
    dll(
        "rasdlg.dll",
        64785,
        "6c4b2ed124519761aa98e3122bc5ba65010a2f68af783ef6b16ff44cbc1913a9",
        &["ucrtbase.dll"],
    ),
    dll(
        "resutils.dll",
        52731,
        "eed7fb6cb34f16178c857e2f661c6a2b9e681d55ef1a6723d869a05461211ab7",
        &[],
    ),
    dll(
        "riched20.dll",
        948688,
        "6ad34a0f47df11d4d59fc2fc74072d73a9cb7b03d9e968d57d56b79200ad732c",
        &["ole32.dll", "oleaut32.dll", "ucrtbase.dll"],
    ),
    dll(
        "riched32.dll",
        58496,
        "c5d9ecf6491eac3b0215ae39b848d0603a86283a8d578bf8ac3fadc8e7c874dc",
        &["riched20.dll", "ucrtbase.dll"],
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
        "rtworkq.dll",
        115787,
        "4363c01d5b4d46f15858e86eb24fe8bd97e4a5b5abdb3056fdd3db55a6573843",
        &["ole32.dll", "ucrtbase.dll"],
    ),
    dll(
        "samlib.dll",
        51811,
        "6f46a5a1bf54699a3079424c3ee71fb21469d0e556ef1127fdb9c054571c7e66",
        &[],
    ),
    dll(
        "sapi.dll",
        727952,
        "5ac4c99fb04963324dfa33a616a0418809f5b4af1cbde680e22e43b76722a1da",
        &["ole32.dll", "oleaut32.dll", "ucrtbase.dll"],
    ),
    dll(
        "scrrun.dll",
        516702,
        "4f85bf3b14cf1f58784e1594683500dafd130a988dfbc5d2b6259543ea675209",
        &["oleaut32.dll", "ucrtbase.dll", "version.dll"],
    ),
    dll(
        "sechost.dll",
        228035,
        "a186b16c2d0983be0ba949fb95199a15c1d965767892f24dfa0695e16d1af61f",
        &["ucrtbase.dll"],
    ),
    dll(
        "security.dll",
        8192,
        "03605c3e7f8baf568f77b099ded863d63703526fbaca0343ed2e661b318ee558",
        &[],
    ),
    dll(
        "sensapi.dll",
        56953,
        "563f0accb4f94a4ee45551b6433a1f0fa087684e84fe23eab760e2b99d2f41c3",
        &["ucrtbase.dll"],
    ),
    dll(
        "setupapi.dll",
        980080,
        "306401dfc44f3bf7db0a3c4292100a4b1ede2a6ae83803ecb4a0c3b6feab5106",
        &["rpcrt4.dll", "ucrtbase.dll"],
    ),
    dll(
        "sfc.dll",
        8192,
        "e1412ce8ee9c1f776152de1889058e7907921b30942b1f8a54645a319d713f89",
        &[],
    ),
    dll(
        "sfc_os.dll",
        64843,
        "c0092236e9de4837d14ebead6fc82ed13873882439534247d5b77341468fd5ef",
        &["ucrtbase.dll"],
    ),
    dll(
        "shcore.dll",
        183960,
        "09e7b522c0c0fc451d4f1db004e629126412bf00d6afc2c3cc005782d98d6583",
        &["ucrtbase.dll"],
    ),
    dll(
        "shdocvw.dll",
        424956,
        "378093ae54d6eef28e7582caac6cfb8f369a51b331cb3ca73abf7f1209b99742",
        &["ucrtbase.dll"],
    ),
    dll(
        "shell32.dll",
        10541327,
        "e8c673d07d1d1c41fddd6f3854290ceef5589bc2be7bc6c7ae32da65a69031f5",
        &["shlwapi.dll", "ucrtbase.dll"],
    ),
    dll(
        "shfolder.dll",
        35826,
        "2a7f63fe75b0d2433fb4579d43a5f50f9cbb5c7f9b4d2045fe14f313af076aff",
        &[],
    ),
    dll(
        "shlwapi.dll",
        819658,
        "84ff72f423b943afa1e42b771e31ccf1936025b142949b29b4d56df486593312",
        &["shcore.dll", "ucrtbase.dll"],
    ),
    dll(
        "slc.dll",
        66036,
        "afd76f744480ffd62478b92e24a141211075b6503a22b7b9faf3aeb58cddb47e",
        &["ucrtbase.dll"],
    ),
    dll(
        "softpub.dll",
        45415,
        "3adace2a0798d8ec31ac7a998201718c8b970c38414f1cfd8d4df611337d8f76",
        &[],
    ),
    dll(
        "sort.exe",
        62708,
        "fa2df0391f1b4f02e338cbe96c84e7a8fcfd7fc082640e428fa847fbb619886b",
        &["ucrtbase.dll"],
    ),
    dll(
        "spoolss.dll",
        104446,
        "bbd76a03e22169ea2426b26e8ed93d80f59d5d545bd12175b3e70c547b41985d",
        &["ucrtbase.dll"],
    ),
    dll(
        "sppc.dll",
        68706,
        "d386cd601c1ce013ffb102101839749139208d670ce04a72afc182dc7688247f",
        &["ucrtbase.dll"],
    ),
    dll(
        "srclient.dll",
        46157,
        "a83a069b28e9b07e4ff112c2daf3e74cc5fe301fee96b4155013e57bc6efe596",
        &[],
    ),
    dll(
        "srvcli.dll",
        50319,
        "c5276c1e0012ec00d97621f7dc2827935a368e7c20e4209428fd1d0aeb6700b2",
        &[],
    ),
    dll(
        "sti.dll",
        360853,
        "3f678194c84604bf478b3b5963f8034c65d9bc70468c361c02dcb78d9f92ba33",
        &["ole32.dll", "oleaut32.dll", "rpcrt4.dll", "ucrtbase.dll"],
    ),
    dll(
        "sxs.dll",
        110905,
        "f5f037b231ff56d401a8937266848cd718d87ccad5e6ae71134d0739be741dbb",
        &["ole32.dll", "oleaut32.dll", "ucrtbase.dll"],
    ),
    dll(
        "t2embed.dll",
        68354,
        "362259915a9f22a71615848efc9ee6daea32cc850b218a8403618f368997021d",
        &["ucrtbase.dll"],
    ),
    dll(
        "tapi32.dll",
        256061,
        "0dc84bae65d8c092b99f3f74df82532d2cdd5bc3a9e9f630352c7c27ef06a48b",
        &["ucrtbase.dll"],
    ),
    dll(
        "tasklist.exe",
        112209,
        "b3896e3fd0499c7220a5e40d8f3408697296bc5a7e566f360b514defc607cc0e",
        &["ucrtbase.dll"],
    ),
    dll(
        "taskschd.dll",
        361703,
        "81bbcdc4db7b13538cd4ded2f5fc00ea8d97be8bf2a416d7136f1085b2017a11",
        &[
            "ole32.dll",
            "oleaut32.dll",
            "rpcrt4.dll",
            "ucrtbase.dll",
            "xmllite.dll",
        ],
    ),
    dll(
        "tbs.dll",
        62836,
        "b443de1f68505f6dc79e514828b2b1e3256deafcfe128ebf4e6289d9c54cc941",
        &["ucrtbase.dll"],
    ),
    dll(
        "tdh.dll",
        69362,
        "a917f007e61bc1f0cd573eae66247187d79fe362db6920e9f78d31957cbebf49",
        &["ucrtbase.dll"],
    ),
    dll(
        "timeout.exe",
        43744,
        "033cb7b9ad1839680c25cd418cc7a4f9c5fd1a5f20492ad3be0e8245b5af4c04",
        &["ucrtbase.dll"],
    ),
    dll(
        "tzres.dll",
        532480,
        "99ca3a3feeef4b5ddb95933dbc527ae8eb2e53350a265725acda9fb38400a937",
        &[],
    ),
    dll(
        "ucrtbase.dll",
        1418926,
        "47c13acd81b3c1d80e0a36c6b295e7f52ac238a31f0ad70b09bc015d4e707ef8",
        &[],
    ),
    dll(
        "uianimation.dll",
        384837,
        "5f8ca02dd6e68a6eff554b4be6c0456d3624bf4dcfb54f58bed877e3afe4737a",
        &["ucrtbase.dll"],
    ),
    dll(
        "uiautomationcore.dll",
        901562,
        "becc109340c9dceab986c3007fa685850094ed792625a8db65c9cd7c80ddd0a1",
        &["ole32.dll", "oleacc.dll", "oleaut32.dll", "ucrtbase.dll"],
    ),
    dll(
        "uiribbon.dll",
        331512,
        "035a3a35340fda98c68c10c8c88295b5bf1af03f14861001ba39327a3a71233c",
        &["ucrtbase.dll"],
    ),
    dll(
        "url.dll",
        65548,
        "4756809792f16029aafe0e1b33b7793df7c2c296de55afe5eadddc21a352b5ce",
        &["shell32.dll", "shlwapi.dll", "ucrtbase.dll"],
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
        "vccorlib140.dll",
        321784,
        "fa264ba5e871ce1395c1bc64068efd33901658a6f1e0d01e051060a45a6063dc",
        &["combase.dll", "oleaut32.dll", "ucrtbase.dll"],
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
        "vcomp90.dll",
        50035,
        "89175f9c28c8cf3d6590368df52c3e3f71b7b8864996926a0ba39c7b433c095f",
        &[],
    ),
    dll(
        "vcruntime140.dll",
        63871,
        "266673251dc47250607fac304671a7694440d85cececab87a041b3cdd5940074",
        &["ucrtbase.dll"],
    ),
    dll(
        "vcruntime140_1.dll",
        85602,
        "0b6960a8386921b2708b48b3dc2f4ddc778ff983e7f41b4c0c5e63a3a3615412",
        &["ucrtbase.dll", "vcruntime140.dll"],
    ),
    dll(
        "version.dll",
        76253,
        "cc5eb16249370f21a4d57372b258518386b60aa5b37455d779d64fb5fae5d296",
        &["ucrtbase.dll"],
    ),
    dll(
        "virtdisk.dll",
        63783,
        "9b586ae1bac4520b2e76ad90a19437eb7189855550e648496b4b2cdef8cff69a",
        &["ucrtbase.dll"],
    ),
    dll(
        "vssapi.dll",
        82704,
        "8e746d186422e1dd8153540ebad83d6c66097186b8e964072ea9183ef1f86e52",
        &["ucrtbase.dll"],
    ),
    dll(
        "wbemdisp.dll",
        237413,
        "0a17a286e81874d2a555bca6f647cafa12ef5c763860467955ec667b3a60e213",
        &["ole32.dll", "oleaut32.dll", "ucrtbase.dll"],
    ),
    dll(
        "wbemprox.dll",
        427468,
        "f14721cafc4df906d51d8469b0837967f0c7c34f19942538ca39aa88400af7fa",
        &[
            "oleaut32.dll",
            "setupapi.dll",
            "ucrtbase.dll",
            "version.dll",
        ],
    ),
    dll(
        "webservices.dll",
        464632,
        "7a735994a5968d19dd4b59b445efc0ed69a9465992dadac08bf2fabee9b8fa4c",
        &["rpcrt4.dll", "ucrtbase.dll"],
    ),
    dll(
        "websocket.dll",
        58006,
        "748470d4fc848e79d995ce3b2e78a849c4e78f9dd0fb855e2d016fbb9060d9f6",
        &["ucrtbase.dll"],
    ),
    dll(
        "wer.dll",
        78087,
        "e63ec367e051221225e11ff59332d50eba60b2b761f00f9a984994dfca0892d0",
        &["ucrtbase.dll"],
    ),
    dll(
        "wevtapi.dll",
        68902,
        "45dd6faed5a4536e91bb7206d9df6d1eec9bc91021223ec033fdc17bf912b45c",
        &["ucrtbase.dll"],
    ),
    dll(
        "wevtsvc.dll",
        54176,
        "59bc918126782a1ddc033aa2652fcac96442c607c677d755f5706e424d8532d9",
        &["ucrtbase.dll"],
    ),
    dll(
        "where.exe",
        58385,
        "fba4431e5f3a8da594ad8dcb1c4fc61f675bc33d92421ff41e01ada61dbec864",
        &["shlwapi.dll", "ucrtbase.dll"],
    ),
    dll(
        "whoami.exe",
        60892,
        "af1ec47b9cd45cd225fa22836b49afe102550d2f8fd1495bd860c77246d200c9",
        &["ucrtbase.dll"],
    ),
    dll(
        "wiaservc.dll",
        357584,
        "e325e618e1a0c90d1be66bead7918c98f3119aae41e5fde3780c33f571734830",
        &["ole32.dll", "ucrtbase.dll"],
    ),
    dll(
        "wimgapi.dll",
        66080,
        "832dab7d3ebf7426e1e86756edcafb495c0870a14c524866ebced72c6044ecdf",
        &["ucrtbase.dll"],
    ),
    dll(
        "winbio.dll",
        52844,
        "ed07d031ecf8b6a165d3fa840b147cc9b34aed15557a24f7855d235a1ea6ab3b",
        &[],
    ),
    dll(
        "winbrand.dll",
        63712,
        "e4c3ba9fee41f6b847ec2eddeeb63583b4953bfd0c8260fdfc1ea4f3ab2d9a39",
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
        "wined3d.dll",
        4282624,
        "ee7ffbdfae7df4e4380c39986f2657a7b40cd215eebf0bf07429bfe70d883572",
        &["ucrtbase.dll"],
    ),
    dll(
        "winemapi.dll",
        71085,
        "60c3e24e958eae1c1d822c1766909d9324029ad91861c3b289a5a0997b7eff6a",
        &["mapi32.dll", "shell32.dll", "shlwapi.dll", "ucrtbase.dll"],
    ),
    dll(
        "winsta.dll",
        76254,
        "2d5eeea3fdf83be5cbb0e6321aa121cb9822fb8fb4c9c9b0ede825bdad1bb6c7",
        &["ucrtbase.dll"],
    ),
    dll(
        "wintrust.dll",
        270257,
        "508ad4071f71c68d3d715456a9f103ab83dbcad4648a90e4411896ee02c9ec23",
        &["crypt32.dll", "ucrtbase.dll"],
    ),
    dll(
        "wintypes.dll",
        287386,
        "b19ab05c353194f7dab5bcc4740eb89626bd4c00ce58002a36c84a9785c4ad77",
        &["combase.dll", "ucrtbase.dll"],
    ),
    dll(
        "winusb.dll",
        62551,
        "52866638cf30e378998d4fd4a92132b1e0f1d2663a955d952bd8ac0058a0fd70",
        &["ucrtbase.dll"],
    ),
    dll(
        "wldap32.dll",
        845327,
        "c55c0d3e33f470aa219650c403507b11a233c616bca93f07974a5d47cd28708b",
        &["ucrtbase.dll"],
    ),
    dll(
        "wldp.dll",
        63994,
        "ccb15358334359effd3349c6fc0d3dc75625a6d9bd19942a01f78f8215d7406f",
        &["ucrtbase.dll"],
    ),
    dll(
        "wmasf.dll",
        48658,
        "6ed8034b293ce403c1b7361c3c20553900b3b4ea143c683615e1fa3aad016930",
        &[],
    ),
    dll(
        "wmi.dll",
        8192,
        "0536fad4fbc4acaacf4649ad106f8723aa8df266fb5c2dfd6754f800ae1d6ce2",
        &[],
    ),
    dll(
        "wmiutils.dll",
        109167,
        "9f226e07d5fed10ac0fe7075f0c181c2ad6a4288c6016793b65b669a83d17fe6",
        &["oleaut32.dll", "ucrtbase.dll"],
    ),
    dll(
        "wmvcore.dll",
        227996,
        "fb4d358c24092df75d9e185d9c739aae523feea406ac1dd26135b0daaa593b91",
        &["ucrtbase.dll"],
    ),
    dll(
        "wsdapi.dll",
        183954,
        "a6e0342576211ed0f438f48d670976eca9f9ad0c382e24924b35a723cdcf6bf8",
        &[
            "bcrypt.dll",
            "rpcrt4.dll",
            "ucrtbase.dll",
            "webservices.dll",
        ],
    ),
    dll(
        "wsock32.dll",
        91731,
        "059dc1b24e7eae90243159880048b9fd172e54f89281fe0518f1bbf52c9bf747",
        &["ucrtbase.dll"],
    ),
    dll(
        "wtsapi32.dll",
        92332,
        "01c6af2246b986976d44244ed398db098074e75dd9bbb957e7bb5b50921e7b22",
        &["ucrtbase.dll"],
    ),
    dll(
        "wuapi.dll",
        431010,
        "bd74e0623f8a5725dfc41807ecec997ba2ea12aec5e304d5beea6bdc5a6c5e53",
        &["ucrtbase.dll"],
    ),
    dll(
        "x3daudio1_1.dll",
        65579,
        "799be9bbbabd0207a65cf6cb230015f286bc3c9b8aa21c52d9411d89661d2b8e",
        &["ucrtbase.dll"],
    ),
    dll(
        "x3daudio1_2.dll",
        65579,
        "35eb40e5fa786ad1d1499b93228345ef53bcb1d0b6678e365218d94ded278f5d",
        &["ucrtbase.dll"],
    ),
    dll(
        "x3daudio1_3.dll",
        65551,
        "462ba776b948318a46b8bdd86ebbe5b4cdeba99353b3bb30b6637c06a0d9fd23",
        &["ucrtbase.dll"],
    ),
    dll(
        "x3daudio1_4.dll",
        65551,
        "e8f2a427c8f19ee44e52b4ca20874df558b40b8dd4d49bee53bc1bd5bb5b9f13",
        &["ucrtbase.dll"],
    ),
    dll(
        "x3daudio1_5.dll",
        65551,
        "f2e867199e8b4f54aed262a8a98686bb14aee74e478fe8cae09b361d702905ed",
        &["ucrtbase.dll"],
    ),
    dll(
        "x3daudio1_6.dll",
        65551,
        "d2507761ce4eab3dfa29db345735d6618f8e85a651e23efa070e7a21d6914030",
        &["ucrtbase.dll"],
    ),
    dll(
        "x3daudio1_7.dll",
        65551,
        "e815549f68c3474afa2f79a609df66a67d387238ea8947bb04219cc9cccfce4d",
        &["ucrtbase.dll"],
    ),
    dll(
        "xactengine2_0.dll",
        716384,
        "95b956ec6c5370ed48d2488e7dc86a7e340da053ed2ca5dd5af21d9ec2858f8d",
        &[
            "mfplat.dll",
            "mfreadwrite.dll",
            "ole32.dll",
            "propsys.dll",
            "ucrtbase.dll",
        ],
    ),
    dll(
        "xactengine2_4.dll",
        716384,
        "9a9d69e02e18b323fee24344ca6bfd730ae8c03242b3fd5438da59c12bd26965",
        &[
            "mfplat.dll",
            "mfreadwrite.dll",
            "ole32.dll",
            "propsys.dll",
            "ucrtbase.dll",
        ],
    ),
    dll(
        "xactengine2_7.dll",
        727760,
        "ec15845770e939c0c17cb9037b17378920b7de39baf85acdc0bd24824e9246af",
        &[
            "mfplat.dll",
            "mfreadwrite.dll",
            "ole32.dll",
            "propsys.dll",
            "ucrtbase.dll",
        ],
    ),
    dll(
        "xactengine2_9.dll",
        727760,
        "ebbe08df096318ed3adac46c8789e81bac8efb53e860e99340a56348730b9916",
        &[
            "mfplat.dll",
            "mfreadwrite.dll",
            "ole32.dll",
            "propsys.dll",
            "ucrtbase.dll",
        ],
    ),
    dll(
        "xactengine3_0.dll",
        726585,
        "f5785afb4d5aaf88d914dcaab240d7c6ad440682535ece1ee707e968d5f33508",
        &[
            "mfplat.dll",
            "mfreadwrite.dll",
            "ole32.dll",
            "propsys.dll",
            "ucrtbase.dll",
        ],
    ),
    dll(
        "xactengine3_1.dll",
        726585,
        "a4bb88b9ad3c4353ba86dafb3a9725bc23c1c9dd7470ed7c29b129368139ef55",
        &[
            "mfplat.dll",
            "mfreadwrite.dll",
            "ole32.dll",
            "propsys.dll",
            "ucrtbase.dll",
        ],
    ),
    dll(
        "xactengine3_2.dll",
        726585,
        "fd1ed1218c694173d78adcb01199649e5ff572b319b72ea08623c9bb830cbce1",
        &[
            "mfplat.dll",
            "mfreadwrite.dll",
            "ole32.dll",
            "propsys.dll",
            "ucrtbase.dll",
        ],
    ),
    dll(
        "xactengine3_3.dll",
        726585,
        "6c5a6565c39d085de748a856303d9811b77d2b98c75577f173213fe19f063df3",
        &[
            "mfplat.dll",
            "mfreadwrite.dll",
            "ole32.dll",
            "propsys.dll",
            "ucrtbase.dll",
        ],
    ),
    dll(
        "xactengine3_4.dll",
        726585,
        "a41965dd37a70c3448a51436ab6c955ba3007a4a2fdc236142895a550712ebc5",
        &[
            "mfplat.dll",
            "mfreadwrite.dll",
            "ole32.dll",
            "propsys.dll",
            "ucrtbase.dll",
        ],
    ),
    dll(
        "xactengine3_5.dll",
        727197,
        "25172ea665719edef2867c532d6b4b848daa0b2cfa7014c0a3458abb6583a0a3",
        &[
            "mfplat.dll",
            "mfreadwrite.dll",
            "ole32.dll",
            "propsys.dll",
            "ucrtbase.dll",
        ],
    ),
    dll(
        "xactengine3_6.dll",
        727197,
        "faadaa41f1f449d790af49bc5cb7bf9f4bbb97ab3e8e544e3a8957678d7b5a0a",
        &[
            "mfplat.dll",
            "mfreadwrite.dll",
            "ole32.dll",
            "propsys.dll",
            "ucrtbase.dll",
        ],
    ),
    dll(
        "xactengine3_7.dll",
        727197,
        "d6b627128b033a8da3f57a5ee3d40c88e2f6272e8e89bffbd9337f87a4b5cee6",
        &[
            "mfplat.dll",
            "mfreadwrite.dll",
            "ole32.dll",
            "propsys.dll",
            "ucrtbase.dll",
        ],
    ),
    dll(
        "xapofx1_1.dll",
        115943,
        "00bcb0fa911062e4285ed377b7172e21cedbcfb7b041787fcc738310d38dcebe",
        &["ole32.dll", "ucrtbase.dll"],
    ),
    dll(
        "xapofx1_2.dll",
        111811,
        "da2df2d2aade271f46d92baec538d50ec6714e1a2ba252d45fdb97d68f1e2b91",
        &["ole32.dll", "ucrtbase.dll"],
    ),
    dll(
        "xapofx1_3.dll",
        115943,
        "aa800cbd3cf516fb8e738faccfb6090cb810741ee0746cc6e95c9348ff1085b1",
        &["ole32.dll", "ucrtbase.dll"],
    ),
    dll(
        "xapofx1_4.dll",
        111811,
        "ac7d8f84f3cb69075bf46285f964c76031c69f1cd3d407962c5c7394491f136e",
        &["ole32.dll", "ucrtbase.dll"],
    ),
    dll(
        "xapofx1_5.dll",
        111811,
        "34916c9ea8aff6fa925d37eb5c4662f615a38df4df0a7adab76977b30bccce53",
        &["ole32.dll", "ucrtbase.dll"],
    ),
    dll(
        "xcopy.exe",
        223798,
        "78f4d1f448b3aacc4ac5a8e737ebb472652848110a6e7966baf1313d7db8d58f",
        &["ucrtbase.dll"],
    ),
    dll(
        "xinput1_1.dll",
        112097,
        "34da1f81921846828aa4342ca41aae16c622894a746262b833d712f7b560eac7",
        &["hid.dll", "setupapi.dll", "ucrtbase.dll"],
    ),
    dll(
        "xinput1_2.dll",
        112097,
        "d76560428fd165c5d10816be7a2974a24d5046eb68c8c20200690350b0a154d3",
        &["hid.dll", "setupapi.dll", "ucrtbase.dll"],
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
        "xinputuap.dll",
        117245,
        "938cb9eb1469e70777c00a281e8a5102b156bb6b0e69160b8c68f0a9fb7671ef",
        &["hid.dll", "setupapi.dll", "ucrtbase.dll"],
    ),
    dll(
        "xmllite.dll",
        168928,
        "5fb157c6d6a203e45ef07b80c6f810ae7a21219823f5bd5a093c8871649d7e5d",
        &["ucrtbase.dll"],
    ),
    dll(
        "xpsprint.dll",
        49674,
        "3c7b7e0e72489276e92bf68e7a58f04a5a33eb40d627b73211c77b776bcf01c1",
        &[],
    ),
    dll(
        "xpssvcs.dll",
        46040,
        "e81f6dcf8c51afcda43e1d519596726f9b272134a18f9d7967c2a49a7df22f42",
        &[],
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
    // Last-resort fallback when HOME is unset: the working dir.
    let base = crate::vfs::volume::home_library_dir("Caches").unwrap_or_else(|| PathBuf::from("."));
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

/// The pinned module an import of `library` loads, if WIE provides it.
///
/// Resolves names the way the loader does: case, path and extension are
/// normalized, and the `api-ms-win-crt-*` sets land on `ucrtbase.dll`. One
/// exception, because [`GuestDll::name`] carries the extension the import
/// names: a library whose suffix the loader does not know as a module (`.acm`,
/// `.ax`, `.ocx` it does) is also looked up without the `.dll` that
/// normalization appends, so `l3codecx.ax` finds its pin.
#[must_use]
pub fn managed_guest_dll(library: &str) -> Option<&'static GuestDll> {
    let normalized = crate::dll_loader::normalize_dll_name(library);
    let name = crate::dll_loader::crt_alias_target(&normalized).unwrap_or(&normalized);
    lookup(name).or_else(|| lookup(name.strip_suffix(".dll")?))
}

/// The pinned DLLs `dll` loads at the first call that needs them.
pub fn delayed_deps(dll: &GuestDll) -> impl Iterator<Item = &'static GuestDll> {
    let row = DELAYED_DEPS.iter().find(|(name, _)| *name == dll.name);
    row.into_iter()
        .flat_map(|(_, deps)| deps.iter().copied().filter_map(lookup))
}

fn lookup(name: &str) -> Option<&'static GuestDll> {
    let idx = GUEST_DLLS
        .binary_search_by_key(&name, |dll| dll.name)
        .ok()?;
    GUEST_DLLS.get(idx)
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

/// Wine's directory for the Common Controls 6 assembly, under
/// `C:\windows\WinSxS`: where a process whose manifest asks for it loads
/// `comctl32.dll` from.
pub const COMCTL32_V6_ASSEMBLY: &str =
    "amd64_microsoft.windows.common-controls_6595b64144ccf1df_6.0.2600.2982_none_deadbeef";

/// Bring the guest DLLs of `system32` up to date.
pub(super) fn seed(system32: &Path) -> std::io::Result<()> {
    match guest_dll_override() {
        Some(dir) => seed_from_dir(&dir, system32)?,
        None => seed_cached(system32)?,
    }
    seed_side_by_side(system32)
}

/// Give the pinned `comctl32_v6.dll` its real name in the side-by-side store.
/// The loader names a module after its file, so the copy must be called
/// `comctl32.dll` for `GetModuleHandle` and later imports to find it.
fn seed_side_by_side(system32: &Path) -> std::io::Result<()> {
    let source = system32.join("comctl32_v6.dll");
    let Some(windows) = system32.parent() else {
        return Ok(());
    };
    if !source.is_file() {
        return Ok(());
    }
    let dir = windows.join("WinSxS").join(COMCTL32_V6_ASSEMBLY);
    let target = dir.join("comctl32.dll");
    if paths_hold_exactly(&target, &source) {
        return Ok(());
    }
    std::fs::create_dir_all(&dir)?;
    install_from_file(&source, &target)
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
    let (Ok(tmeta), Ok(smeta)) = (std::fs::metadata(target), std::fs::metadata(source)) else {
        return false;
    };
    if !tmeta.is_file() || !smeta.is_file() || tmeta.len() != smeta.len() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if tmeta.dev() == smeta.dev() && tmeta.ino() == smeta.ino() {
            return true;
        }
    }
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

/// Link or copy `source` over `target` through stage-and-rename.
///
/// Tries a zero-copy hard link first (O(1), 0 extra disk bytes on APFS/POSIX);
/// falls back to streaming `fs::copy` only across filesystems (`EXDEV`) or on
/// filesystems that forbid hard links.
fn install_from_file(source: &Path, target: &Path) -> std::io::Result<()> {
    let staged = target.with_extension(format!("tmp{}", std::process::id()));
    drop(std::fs::remove_file(&staged));
    if std::fs::hard_link(source, &staged).is_err()
        && let Err(err) = std::fs::copy(source, &staged)
    {
        drop(std::fs::remove_file(&staged));
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&staged, target) {
        drop(std::fs::remove_file(&staged));
        return Err(err);
    }
    // Renaming one link of a file over another does nothing, and leaves both.
    drop(std::fs::remove_file(&staged));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installing_a_file_twice_leaves_only_the_target() {
        let dir = std::env::temp_dir().join(format!("wie-install-twice-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test directory");
        let source = dir.join("source.dll");
        let target = dir.join("target.dll");
        std::fs::write(&source, b"dll").expect("source");
        for _ in 0..2 {
            install_from_file(&source, &target).expect("install");
        }
        let count = std::fs::read_dir(&dir).expect("listing").count();
        std::fs::remove_dir_all(&dir).expect("cleanup");
        assert_eq!(count, 2, "the source and the target");
    }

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
        // A pin keeps the extension the import names, so the `.dll` that
        // normalization appends must not decide the lookup.
        assert_eq!(name("l3codecx.ax"), Some("l3codecx.ax"));
        assert_eq!(name("L3CODECA.ACM"), Some("l3codeca.acm"));
        assert_eq!(name("hhctrl.ocx"), Some("hhctrl.ocx"));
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
        for pair in GUEST_DLLS.windows(2) {
            assert!(
                pair[0].name < pair[1].name,
                "GUEST_DLLS must stay strictly sorted for binary search: {} >= {}",
                pair[0].name,
                pair[1].name
            );
        }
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
        for (name, deps) in DELAYED_DEPS {
            let dll = lookup(name).expect("a delayed row names a pin");
            assert_eq!(delayed_deps(dll).count(), deps.len(), "{name}");
        }
    }
}
