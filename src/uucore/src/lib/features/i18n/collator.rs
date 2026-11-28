// This file is part of the uutils coreutils package.
//
// For the full copyright and license information, please view the LICENSE
// file that was distributed with this source code.

use std::cmp::Ordering;
use std::sync::OnceLock;

use icu_collator::{self, CollatorBorrowed};

use crate::i18n::{DEFAULT_LOCALE, get_collating_locale};

pub use icu_collator::options::{
    AlternateHandling, CaseLevel, CollatorOptions, MaxVariable, Strength,
};

#[cfg(target_os = "linux")]
mod host;

/// The comparison backend selected for the process.
///
/// Exactly one is installed, by whichever of [`try_init_collator`],
/// [`init_collator`] or [`init_locale_collation`] runs first, so a later
/// initialization cannot shadow an earlier one.
#[derive(Debug)]
enum Backend {
    /// ICU/CLDR data, used where the host C library is not.
    Icu(CollatorBorrowed<'static>),
    /// The host C library's collation.
    #[cfg(target_os = "linux")]
    Host(host::HostCollator),
    /// Plain byte comparison, which is C/POSIX order.
    Bytewise,
}

static COLLATOR: OnceLock<Backend> = OnceLock::new();

/// Will initialize the collator if not already initialized.
/// returns `true` if initialization happened
pub fn try_init_collator(opts: CollatorOptions) -> bool {
    COLLATOR
        .set(Backend::Icu(
            CollatorBorrowed::try_new(get_collating_locale().0.clone().into(), opts).unwrap(),
        ))
        .is_ok()
}

/// Will initialize the collator and panic if already initialized.
pub fn init_collator(opts: CollatorOptions) {
    COLLATOR
        .set(Backend::Icu(
            CollatorBorrowed::try_new(get_collating_locale().0.clone().into(), opts).unwrap(),
        ))
        .expect("Collator already initialized");
}

/// Check if locale collation should be used.
///
/// Before initialization this is the locale test; once a backend is installed it
/// reports that backend, so host collation reads as active and byte comparison
/// as inactive.
pub fn should_use_locale_collation() -> bool {
    match COLLATOR.get() {
        Some(Backend::Bytewise) => false,
        #[cfg(target_os = "linux")]
        Some(Backend::Host(_)) => true,
        Some(Backend::Icu(_)) | None => get_collating_locale().0 != DEFAULT_LOCALE,
    }
}

/// Whether the installed backend is the host C library's collation.
///
/// GNU has no separate last-resort byte tie-break, so lines the host declares
/// equal stay equal; callers that add one must skip it while this is `true`.
pub fn uses_host_collation() -> bool {
    #[cfg(target_os = "linux")]
    {
        matches!(COLLATOR.get(), Some(Backend::Host(_)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// The collating locale exactly as it appears in the environment, codeset and
/// modifier included, so the C library resolves the same name `setlocale` would
/// use.
///
/// Same precedence as [`crate::i18n::get_locale_from_env`]: the first non-empty
/// of `LC_ALL`, `LC_COLLATE`, `LANG`.
#[cfg(target_os = "linux")]
fn env_collating_locale() -> Option<String> {
    ["LC_ALL", "LC_COLLATE", "LANG"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
}

/// Initialize locale-aware collation, at most once per process.
///
/// The backend is picked by whichever collation entry point runs first. On Linux
/// the host C library is preferred, because that is what GNU `sort` and `ls`
/// compare with: the locale name is passed to `newlocale` exactly as it appears
/// in the environment (issue #16690). C/POSIX and a locale the host does not know
/// use byte comparison, as GNU does. Elsewhere a UTF-8, non-C locale keeps the
/// ICU collator.
///
/// # Returns
///
/// `true` if locale-aware collation is active, `false` if plain byte comparison
/// is used.
///
/// # Example
///
/// ```
/// use uucore::i18n::collator::init_locale_collation;
///
/// if init_locale_collation() {
///     // Using locale-aware collation
/// } else {
///     // Using byte comparison (C/POSIX locale)
/// }
/// ```
pub fn init_locale_collation() -> bool {
    match COLLATOR.get_or_init(select_backend) {
        Backend::Bytewise => false,
        #[cfg(target_os = "linux")]
        Backend::Host(_) => true,
        Backend::Icu(_) => should_use_locale_collation(),
    }
}

fn select_backend() -> Backend {
    #[cfg(target_os = "linux")]
    {
        let Some(locale) = env_collating_locale() else {
            return Backend::Bytewise;
        };
        if matches!(locale.as_str(), "C" | "POSIX")
            || locale.eq_ignore_ascii_case("C.UTF-8")
            || locale.eq_ignore_ascii_case("C.UTF8")
        {
            return Backend::Bytewise;
        }
        match host::HostCollator::new(&locale) {
            Some(collator) => Backend::Host(collator),
            None => Backend::Bytewise,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        use crate::i18n::UEncoding;

        let (locale, encoding) = get_collating_locale();
        if *encoding != UEncoding::Utf8 || *locale == DEFAULT_LOCALE {
            return Backend::Bytewise;
        }
        let mut opts = CollatorOptions::default();
        opts.alternate_handling = Some(AlternateHandling::Shifted);
        opts.strength = Some(Strength::Quaternary);
        Backend::Icu(CollatorBorrowed::try_new(locale.clone().into(), opts).unwrap())
    }
}

/// Compute the locale collation sort key for the given input bytes and append it
/// to `buf`.
///
/// This allows pre-computing sort keys once per line, then comparing them with
/// simple byte comparison during sorting (much faster than comparing per pair).
/// The key encodes exactly the order [`locale_cmp`] gives for the same backend.
pub fn compute_sort_key_utf8(input: &[u8], buf: &mut Vec<u8>) {
    match COLLATOR.get() {
        #[cfg(target_os = "linux")]
        Some(Backend::Host(collator)) => collator.append_key(input, buf),
        Some(Backend::Icu(collator)) => collator
            .write_sort_key_utf8_to(input, buf)
            .expect("ICU write_sort_key_utf8_to failed"),
        // Byte order is the collation order, so the input is the key.
        Some(Backend::Bytewise) => buf.extend_from_slice(input),
        None => panic!("compute_sort_key_utf8 called before collator initialization"),
    }
}

/// Compare both strings with regard to the current locale.
pub fn locale_cmp(left: &[u8], right: &[u8]) -> Ordering {
    match COLLATOR.get() {
        // Host collation already covers every alias of the locale it was built
        // from, so it is dispatched before the parsed-locale 'C' test.
        #[cfg(target_os = "linux")]
        Some(Backend::Host(collator)) => collator.compare(left, right),
        Some(Backend::Icu(collator)) => {
            // If the detected locale is 'C', just do byte-wise comparison
            if get_collating_locale().0 == DEFAULT_LOCALE {
                left.cmp(right)
            } else {
                collator.compare_utf8(left, right)
            }
        }
        // Byte comparison, either chosen for the locale or as a last resort.
        Some(Backend::Bytewise) | None => left.cmp(right),
    }
}
