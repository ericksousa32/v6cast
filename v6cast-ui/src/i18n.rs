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

/// Declares [`Strings`] and its [`Strings::all`], so no field can be left
/// out of the checks over the whole table.
macro_rules! strings {
    ($($(#[doc = $doc:literal])* $name:ident,)*) => {
        /// Every string the interface shows.
        pub struct Strings {
            $($(#[doc = $doc])* pub $name: &'static str,)*
        }

        impl Strings {
            /// Every string, for checks over the whole table.
            pub fn all(&self) -> Vec<(&'static str, &'static str)> {
                vec![$((stringify!($name), self.$name),)*]
            }
        }
    };
}

strings! {
    home,
    share,
    watch,
    /// Tooltip of the language button: names the current language.
    language,
    welcome,
    welcome_sub,
    share_card,
    share_card_sub,
    watch_card,
    watch_card_sub,
    /// Sidebar title on the share screen.
    source,
    /// Sidebar title on the home and watch screens.
    recent,
    nothing_yet,
    share_not_ready,
    /// The user's status under their name.
    idle,
    watching,
    invite,
    invite_hint,
    address,
    token,
    your_name,
    /// Switches the form to typing the address and the token.
    manual_on,
    /// Switches the form back to one invite line.
    manual_off,
    connect,
    /// Followed by the host's address.
    connecting,
    cancel,
    waiting_picture,
    leave,
    mute,
    unmute,
    volume,
    stats,
    fullscreen,
    exit_fullscreen,
    stat_stream,
    stat_shown,
    stat_rtt,
    stat_bitrate,
    stat_decoder,
    stat_audio,
    audio_muted,
    audio_none,
    audio_unavailable,
    audio_waiting,
    local_host_muted,
    err_not_invite,
    err_bad_address,
    err_bad_port,
    err_no_token,
    err_bad_encoding,
    err_token_short,
    err_token_long,
    err_name_empty,
    err_name_long,
    err_rejected,
    /// `{port}` is replaced by the host's port.
    err_no_answer,
    err_unreachable,
    err_no_decoder,
    err_failed,
    ended_host,
    ended_lost,
    ended_protocol,
    ended_decoder,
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
    idle: "Idle",
    watching: "Watching",
    invite: "Invite",
    invite_hint: "Paste the invite here",
    address: "Address",
    token: "Token",
    your_name: "Your name",
    manual_on: "Type the address and token instead",
    manual_off: "Paste an invite instead",
    connect: "Connect",
    connecting: "Connecting to",
    cancel: "Cancel",
    waiting_picture: "Waiting for the first picture…",
    leave: "Leave",
    mute: "Mute (M)",
    unmute: "Unmute (M)",
    volume: "Volume",
    stats: "Statistics",
    fullscreen: "Full screen (F11)",
    exit_fullscreen: "Exit full screen (Esc)",
    stat_stream: "Stream",
    stat_shown: "Shown",
    stat_rtt: "Round trip",
    stat_bitrate: "Bitrate",
    stat_decoder: "Decoder",
    stat_audio: "Audio",
    audio_muted: "muted",
    audio_none: "not sent",
    audio_unavailable: "unavailable",
    audio_waiting: "waiting",
    local_host_muted: "The host is on this computer, so the audio starts muted to avoid an echo.",
    err_not_invite: "This is not an invite: an invite starts with v6cast://",
    err_bad_address: "The address is not a valid IPv6 address.",
    err_bad_port: "The port must be a number from 1 to 65535.",
    err_no_token: "The invite has no token after the #.",
    err_bad_encoding: "The token in the invite is damaged. Copy the invite again.",
    err_token_short: "The token is too short: it needs at least 16 characters.",
    err_token_long: "The token is too long: at most 255 bytes.",
    err_name_empty: "Type your name.",
    err_name_long: "The name is too long: at most 64 bytes.",
    err_rejected: "The host did not accept the token. Ask for the invite again.",
    err_no_answer: "The host did not answer. Check the address, and that the host's firewall and router let UDP port {port} in.",
    err_unreachable: "Could not reach the host.",
    err_no_decoder: "No H.264 decoder works on this computer.",
    err_failed: "Could not connect.",
    ended_host: "The host stopped sharing.",
    ended_lost: "The connection to the host was lost.",
    ended_protocol: "The host sent something this version does not understand. Both sides should run the same version.",
    ended_decoder: "The video decoder stopped. Connect again.",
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
    idle: "Livre",
    watching: "Assistindo",
    invite: "Convite",
    invite_hint: "Cole o convite aqui",
    address: "Endereço",
    token: "Token",
    your_name: "Seu nome",
    manual_on: "Digitar o endereço e o token",
    manual_off: "Colar um convite",
    connect: "Conectar",
    connecting: "Conectando a",
    cancel: "Cancelar",
    waiting_picture: "Aguardando a primeira imagem…",
    leave: "Sair",
    mute: "Silenciar (M)",
    unmute: "Ativar som (M)",
    volume: "Volume do som",
    stats: "Estatísticas",
    fullscreen: "Tela cheia (F11)",
    exit_fullscreen: "Sair da tela cheia (Esc)",
    stat_stream: "Transmissão",
    stat_shown: "Exibido",
    stat_rtt: "Ida e volta",
    stat_bitrate: "Taxa",
    stat_decoder: "Decodificador",
    stat_audio: "Áudio",
    audio_muted: "mudo",
    audio_none: "não enviado",
    audio_unavailable: "indisponível",
    audio_waiting: "aguardando",
    local_host_muted: "O host está neste computador, então o áudio começa mudo para evitar eco.",
    err_not_invite: "Isto não é um convite: um convite começa com v6cast://",
    err_bad_address: "O endereço não é um IPv6 válido.",
    err_bad_port: "A porta deve ser um número de 1 a 65535.",
    err_no_token: "O convite não tem o token depois do #.",
    err_bad_encoding: "O token do convite está corrompido. Copie o convite de novo.",
    err_token_short: "O token é curto demais: precisa de pelo menos 16 caracteres.",
    err_token_long: "O token é longo demais: no máximo 255 bytes.",
    err_name_empty: "Digite seu nome.",
    err_name_long: "O nome é longo demais: no máximo 64 bytes.",
    err_rejected: "O host não aceitou o token. Peça o convite de novo.",
    err_no_answer: "O host não respondeu. Confira o endereço e se o firewall e o roteador do host deixam entrar a porta UDP {port}.",
    err_unreachable: "Não foi possível alcançar o host.",
    err_no_decoder: "Nenhum decodificador H.264 funciona neste computador.",
    err_failed: "Não foi possível conectar.",
    ended_host: "O host parou de compartilhar.",
    ended_lost: "A conexão com o host caiu.",
    ended_protocol: "O host enviou algo que esta versão não entende. Os dois lados devem usar a mesma versão.",
    ended_decoder: "O decodificador de vídeo parou. Conecte de novo.",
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
            for (name, s) in lang.strings().all() {
                assert!(!s.trim().is_empty(), "{lang:?} {name} is empty");
            }
        }
    }

    #[test]
    fn the_portuguese_table_is_translated() {
        // A string the same in both is most likely a copy left untranslated;
        // these few are the same word in Portuguese.
        const SAME_WORD: &[&str] = &["token"];
        let en = Lang::En.strings().all();
        let pt = Lang::Pt.strings().all();
        let same: Vec<_> = en
            .iter()
            .zip(&pt)
            .filter(|(a, b)| a.1 == b.1 && !SAME_WORD.contains(&a.0))
            .collect();
        assert!(same.is_empty(), "untranslated: {same:?}");
    }
}
