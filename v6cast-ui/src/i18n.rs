//! The interface's text in English and Portuguese.
//!
//! Every visible string lives in one [`Strings`] table per language, so a
//! missing translation is a build error rather than an English word left in
//! the Portuguese interface.

/// A language the interface is written in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    En,
    Pt,
}

impl Lang {
    /// The language for a locale tag such as `pt-BR`, `pt_PT.UTF-8` or
    /// `en-US`: Portuguese for any `pt` tag, English otherwise.
    pub fn from_locale(tag: Option<&str>) -> Self {
        let primary = tag
            .unwrap_or("")
            .split(['-', '_', '.', '@'])
            .next()
            .unwrap_or("");
        if primary.eq_ignore_ascii_case("pt") {
            Lang::Pt
        } else {
            Lang::En
        }
    }

    /// The language of the system's locale.
    pub fn system() -> Self {
        Self::from_locale(sys_locale::get_locale().as_deref())
    }

    /// The other language: what the language button switches to.
    pub fn other(self) -> Self {
        match self {
            Lang::En => Lang::Pt,
            Lang::Pt => Lang::En,
        }
    }

    /// The two-letter label of the language button.
    pub fn short(self) -> &'static str {
        match self {
            Lang::En => "EN",
            Lang::Pt => "PT",
        }
    }

    /// The interface's text in this language.
    pub fn strings(self) -> &'static Strings {
        match self {
            Lang::En => &EN,
            Lang::Pt => &PT,
        }
    }
}

/// Every string the interface shows.
pub struct Strings {
    pub home: &'static str,
    pub share: &'static str,
    pub watch: &'static str,
    /// Tooltip of the language button: names the current language.
    pub language: &'static str,
    pub welcome: &'static str,
    pub welcome_sub: &'static str,
    pub share_card: &'static str,
    pub share_card_sub: &'static str,
    pub watch_card: &'static str,
    pub watch_card_sub: &'static str,
    /// Sidebar title on the share screen.
    pub source: &'static str,
    /// Sidebar title on the home and watch screens.
    pub recent: &'static str,
    pub nothing_yet: &'static str,
    pub share_not_ready: &'static str,
    pub watch_not_ready: &'static str,
    /// The user's status under their name.
    pub idle: &'static str,
}

impl Strings {
    /// Every string, for checks over the whole table.
    pub fn all(&self) -> [&'static str; 16] {
        [
            self.home,
            self.share,
            self.watch,
            self.language,
            self.welcome,
            self.welcome_sub,
            self.share_card,
            self.share_card_sub,
            self.watch_card,
            self.watch_card_sub,
            self.source,
            self.recent,
            self.nothing_yet,
            self.share_not_ready,
            self.watch_not_ready,
            self.idle,
        ]
    }
}

static EN: Strings = Strings {
    home: "Home",
    share: "Share",
    watch: "Watch",
    language: "Language: English",
    welcome: "Share a screen or watch one",
    welcome_sub: "Direct over IPv6. No account, no server in the middle.",
    share_card: "Share my screen",
    share_card_sub: "Pick a monitor or a window, then send the invite.",
    watch_card: "Watch a screen",
    watch_card_sub: "Paste the invite you received.",
    source: "Source",
    recent: "Recent",
    nothing_yet: "Nothing here yet.",
    share_not_ready:
        "Sharing from this window comes in the next version. Until then, use the host program.",
    watch_not_ready:
        "Watching from this window comes in the next version. Until then, use the view program.",
    idle: "Idle",
};

static PT: Strings = Strings {
    home: "Início",
    share: "Compartilhar",
    watch: "Assistir",
    language: "Idioma: português",
    welcome: "Compartilhe uma tela ou assista a uma",
    welcome_sub: "Direto por IPv6. Sem conta, sem servidor no meio.",
    share_card: "Compartilhar minha tela",
    share_card_sub: "Escolha um monitor ou uma janela e envie o convite.",
    watch_card: "Assistir a uma tela",
    watch_card_sub: "Cole o convite que você recebeu.",
    source: "Fonte",
    recent: "Recentes",
    nothing_yet: "Nada aqui ainda.",
    share_not_ready:
        "Compartilhar por esta janela chega na próxima versão. Até lá, use o programa host.",
    watch_not_ready:
        "Assistir por esta janela chega na próxima versão. Até lá, use o programa view.",
    idle: "Livre",
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portuguese_locales_pick_portuguese() {
        for tag in ["pt", "pt-BR", "pt_BR.UTF-8", "PT-pt", "pt@euro"] {
            assert_eq!(Lang::from_locale(Some(tag)), Lang::Pt, "{tag}");
        }
    }

    #[test]
    fn other_locales_pick_english() {
        for tag in ["en-US", "de_DE.UTF-8", "C", "POSIX", "", "ptx", "es-PT"] {
            assert_eq!(Lang::from_locale(Some(tag)), Lang::En, "{tag}");
        }
        assert_eq!(Lang::from_locale(None), Lang::En);
    }

    #[test]
    fn the_button_switches_between_the_two() {
        assert_eq!(Lang::En.other(), Lang::Pt);
        assert_eq!(Lang::Pt.other(), Lang::En);
        assert_eq!(Lang::Pt.other().other(), Lang::Pt);
    }

    #[test]
    fn no_string_is_empty() {
        for lang in [Lang::En, Lang::Pt] {
            for (i, s) in lang.strings().all().iter().enumerate() {
                assert!(!s.trim().is_empty(), "{lang:?} string {i} is empty");
            }
        }
    }

    #[test]
    fn the_portuguese_table_is_translated() {
        // A string the same in both is most likely a copy left untranslated.
        let en = Lang::En.strings().all();
        let pt = Lang::Pt.strings().all();
        let same: Vec<_> = en.iter().zip(&pt).filter(|(a, b)| a == b).collect();
        assert!(same.is_empty(), "untranslated: {same:?}");
    }
}
