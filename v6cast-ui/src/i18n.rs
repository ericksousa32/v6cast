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
    /// Under `nothing_yet` in the Recent list.
    recent_hint,
    /// A host of the Recent list whose invite was refused.
    recent_expired,
    /// The button that takes a host out of the Recent list.
    recent_forget,
    /// A host that gave itself no name.
    unnamed_host,
    /// When a host was last watched; `{n}` is a number.
    ago_now,
    ago_minutes,
    ago_hours,
    ago_yesterday,
    ago_days,
    /// The tab that shows or hides the column while live.
    show_list,
    hide_list,
    /// The user's status under their name.
    idle,
    /// The gear's tooltip and the settings panel's title.
    settings,
    close,
    /// A section of the settings panel, and its heading.
    settings_system,
    settings_general,
    hardware_acceleration,
    hardware_acceleration_sub,
    settings_recent,
    settings_recent_sub,
    clear_recent,
    watching,
    invite,
    invite_hint,
    address,
    token,
    your_name,
    /// The watch form's checkbox.
    remember_invite,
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
    echo_muted,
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
    err_no_route,
    err_unreachable,
    err_no_decoder,
    err_version,
    err_impostor,
    err_failed,
    ended_host,
    ended_lost,
    ended_protocol,
    ended_decoder,
    sharing,
    monitor,
    window,
    monitors,
    windows,
    /// Under the two kinds, on Linux.
    dialog_note,
    /// Asked before a shared window gives way to a whole monitor.
    confirm_monitor_title,
    confirm_monitor_text,
    confirm_monitor,
    switching,
    switching_dialog,
    /// `{source}` is the monitor or window now shared.
    switched,
    sources_failed,
    primary,
    minimized,
    quality,
    frame_rate,
    audio_on,
    audio_off,
    token_auto,
    token_fixed,
    show,
    hide,
    copy,
    copied,
    copy_short,
    invite_send_hint,
    /// Over the invite's address picker.
    invite_address,
    /// The picker's first choice: the public IPv6 address, found by itself.
    address_auto,
    address_public_v6,
    /// A VPN that gives IPv6 addresses (Tailscale, ZeroTier).
    address_private_v6,
    fixed_label,
    preview_note,
    preview_badge,
    profile,
    /// `{fps}` is replaced by the frame rate sent.
    sent_fps,
    no_address,
    /// `{port}` is replaced by the port.
    port_note,
    start,
    starting,
    starting_dialog,
    stop,
    live,
    border_note,
    stat_viewers,
    stat_sent,
    stat_encoder,
    stat_target,
    stat_loss,
    viewers_none,
    joining,
    activity,
    /// `{name}` is replaced by the viewer's name.
    joined,
    left,
    left_lost,
    /// `{name}` and `{profile}`.
    asked,
    /// `{to}` is replaced by the quality now sent.
    lowered,
    /// After `lowered`, on the screen while the quality is lower.
    comes_back,
    /// `{to}` is replaced by the quality now sent.
    raised,
    /// `{from}` is replaced by the quality before.
    go_back,
    /// `{size}` is replaced by the size.
    no_encoder,
    plan_system,
    plan_app,
    plan_process,
    plan_none,
    silent_owner,
    silent_quiet,
    silent_no_sink,
    silent_unsupported,
    silent_pipewire,
    silent_newer_windows,
    silent_wasapi,
    err_needs_pipewire,
    err_source_gone,
    err_capture,
    err_port_in_use,
    err_share_failed,
    capture_ended,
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
    recent_hint: "Tick “Remember in Recent” when you connect to keep a host here.",
    recent_expired: "Invite expired",
    recent_forget: "Forget",
    unnamed_host: "Unnamed host",
    ago_now: "Just now",
    ago_minutes: "{n} min ago",
    ago_hours: "{n} h ago",
    ago_yesterday: "Yesterday",
    ago_days: "{n} days ago",
    show_list: "Show the list",
    hide_list: "Hide the list",
    idle: "Idle",
    settings: "Settings",
    close: "Close",
    settings_system: "System",
    settings_general: "General",
    hardware_acceleration: "Use hardware acceleration",
    hardware_acceleration_sub: "Encodes and decodes the video on the GPU, which leaves the processor free and keeps the picture smooth. Turn it off if the picture shows glitches or the video does not start: it then runs on the processor, which works harder.",
    settings_recent: "Remembered invites",
    settings_recent_sub: "The invites you choose to remember are kept encrypted on this computer, with a key only your account can read. Clearing the list also deletes the key.",
    clear_recent: "Clear the list",
    watching: "Watching",
    invite: "Invite",
    invite_hint: "Paste the invite here",
    address: "Address",
    token: "Token",
    your_name: "Your name",
    remember_invite: "Remember in Recent",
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
    echo_muted: "This computer shares its sound, which would carry this audio back out: it stays muted while you share, to avoid an echo.",
    err_not_invite: "This is not an invite: an invite starts with v6cast://",
    err_bad_address: "The address is not a valid IPv6 or IPv4 address.",
    err_bad_port: "The port must be a number from 1 to 65535.",
    err_no_token: "The invite has no token after the #.",
    err_bad_encoding: "The token in the invite is damaged. Copy the invite again.",
    err_token_short: "The token is too short: it needs at least 16 characters.",
    err_token_long: "The token is too long: at most 255 bytes.",
    err_name_empty: "Type your name.",
    err_name_long: "The name is too long: at most 64 bytes.",
    err_rejected: "The host did not accept the token. Ask for the invite again.",
    err_no_answer: "The host did not answer. Check the address, or contact the host.",
    err_no_route: "This computer has no route to the host's address. Check that your connection has IPv6, or that the VPN is connected.",
    err_unreachable: "Could not reach the host. Check the address, or contact the host.",
    err_no_decoder: "No H.264 decoder works on this computer, so the video cannot be shown.",
    err_version: "The host uses another version of v6cast. You both need the same version.",
    err_impostor: "The computer at this address did not prove that it knows the token, so it may not be the host. Check the invite with the host.",
    err_failed: "Could not connect. Try again.",
    ended_host: "The host stopped sharing.",
    ended_lost: "The connection to the host was lost.",
    ended_protocol: "The host sent something this version does not understand. Check with the host that you both use the same version of v6cast.",
    ended_decoder: "The video decoder stopped. Connect again.",
    sharing: "Sharing",
    monitor: "Monitor",
    window: "Window",
    monitors: "Monitors",
    windows: "Windows",
    dialog_note: "Your desktop asks which one when you start.",
    confirm_monitor_title: "Share the whole monitor?",
    confirm_monitor_text: "Viewers will see everything on the monitor, not only the window.",
    confirm_monitor: "Share the monitor",
    switching: "Changing the source…",
    switching_dialog: "Pick the new source in the system's dialog.",
    switched: "Sharing {source}",
    sources_failed: "Could not list the monitors and windows. Refresh the list to try again.",
    primary: "primary",
    minimized: "minimized",
    quality: "Quality",
    frame_rate: "Frame rate",
    audio_on: "On",
    audio_off: "Off",
    token_auto: "New each session",
    token_fixed: "Fixed token",
    show: "Show",
    hide: "Hide",
    copy: "Copy invite",
    copied: "Copied",
    copy_short: "Copy",
    invite_send_hint: "Send it to the people who will watch.",
    invite_address: "Address",
    address_auto: "Automatic (public IPv6)",
    address_public_v6: "public IPv6",
    address_private_v6: "private IPv6",
    fixed_label: "Fixed token",
    preview_note: "The preview of what is sent shows once sharing starts.",
    preview_badge: "Preview",
    profile: "Profile",
    sent_fps: "{fps} fps sent",
    no_address: "This computer has no global IPv6 address: only viewers on this computer can connect.",
    port_note: "Viewers come in on UDP port {port}: open it in the firewall and the router.",
    start: "Start sharing",
    starting: "Starting…",
    starting_dialog: "Choose what to share in your desktop's dialog.",
    stop: "Stop",
    live: "Live",
    border_note: "Windows draws a yellow border around the shared window.",
    stat_viewers: "Viewers",
    stat_sent: "Sent",
    stat_encoder: "Encoder",
    stat_target: "target",
    stat_loss: "Loss",
    viewers_none: "No one is watching yet. Send the invite.",
    joining: "joining…",
    activity: "Activity",
    joined: "{name} joined",
    left: "{name} left",
    left_lost: "{name} lost the connection",
    asked: "{name} asks for {profile}",
    lowered: "The encoder could not keep up, so the quality went down to {to}.",
    comes_back: "It comes back by itself once the encoder has room.",
    raised: "The encoder has room again, so the quality went back up to {to}.",
    go_back: "Back to {from}",
    no_encoder: "No encoder works at {size}: nothing is sent. Pick a lower quality.",
    plan_system: "system",
    plan_app: "window's app",
    plan_process: "window's app",
    plan_none: "none",
    silent_owner: "the window could not be tied to an application",
    silent_quiet: "the application plays no sound",
    silent_no_sink: "there is no output device",
    silent_unsupported: "not available in this build",
    silent_pipewire: "PipeWire refused the stream",
    silent_newer_windows: "a window's own sound needs Windows 10 version 2004 or newer",
    silent_wasapi: "Windows audio refused the stream",
    err_needs_pipewire: "This build cannot capture the screen: it was built without PipeWire.",
    err_source_gone: "The chosen monitor or window is gone. Pick another.",
    err_capture: "Could not start the capture. Try again.",
    err_port_in_use: "UDP port {port} is in use. Is v6cast already sharing?",
    err_share_failed: "Could not start sharing. Try again.",
    capture_ended: "The capture stopped: the shared window closed, or the desktop ended the sharing.",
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
    recent_hint: "Marque “Lembrar nos Recentes” ao conectar para manter um host aqui.",
    recent_expired: "Convite expirado",
    recent_forget: "Esquecer",
    unnamed_host: "Host sem nome",
    ago_now: "Agora mesmo",
    ago_minutes: "Há {n} min",
    ago_hours: "Há {n} h",
    ago_yesterday: "Ontem",
    ago_days: "Há {n} dias",
    show_list: "Mostrar a lista",
    hide_list: "Ocultar a lista",
    idle: "Livre",
    settings: "Configurações",
    close: "Fechar",
    settings_system: "Sistema",
    settings_general: "Geral",
    hardware_acceleration: "Usar aceleração de hardware",
    hardware_acceleration_sub: "Codifica e decodifica o vídeo na GPU, o que deixa o processador livre e a imagem mais suave. Desative caso a imagem tenha falhas ou o vídeo não comece: ele passa a rodar no processador, que trabalha mais.",
    settings_recent: "Convites lembrados",
    settings_recent_sub: "Os convites que você escolhe lembrar ficam cifrados neste computador, com uma chave que só a sua conta consegue ler. Limpar a lista também apaga a chave.",
    clear_recent: "Limpar a lista",
    watching: "Assistindo",
    invite: "Convite",
    invite_hint: "Cole o convite aqui",
    address: "Endereço",
    token: "Token",
    your_name: "Seu nome",
    remember_invite: "Lembrar nos Recentes",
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
    echo_muted: "Este computador compartilha o som dele, que levaria este áudio de volta: ele fica mudo enquanto você compartilha, para evitar eco.",
    err_not_invite: "Isto não é um convite: um convite começa com v6cast://",
    err_bad_address: "O endereço não é um IPv6 ou IPv4 válido.",
    err_bad_port: "A porta deve ser um número de 1 a 65535.",
    err_no_token: "O convite não tem o token depois do #.",
    err_bad_encoding: "O token do convite está corrompido. Copie o convite de novo.",
    err_token_short: "O token é curto demais: precisa de pelo menos 16 caracteres.",
    err_token_long: "O token é longo demais: no máximo 255 bytes.",
    err_name_empty: "Digite seu nome.",
    err_name_long: "O nome é longo demais: no máximo 64 bytes.",
    err_rejected: "O host não aceitou o token. Peça o convite de novo.",
    err_no_answer: "O host não respondeu. Confira o endereço ou entre em contato com ele.",
    err_no_route: "Este computador não tem rota até o endereço do host. Confira se a sua conexão tem IPv6, ou se a VPN está conectada.",
    err_unreachable: "Não foi possível alcançar o host. Confira o endereço ou entre em contato com ele.",
    err_no_decoder: "Nenhum decodificador H.264 funciona neste computador, então o vídeo não pode ser exibido.",
    err_version: "O host usa outra versão do v6cast. Vocês dois precisam da mesma versão.",
    err_impostor: "O computador neste endereço não provou que conhece o token, então pode não ser o host. Confira o convite com o host.",
    err_failed: "Não foi possível conectar. Tente de novo.",
    ended_host: "O host parou de compartilhar.",
    ended_lost: "A conexão com o host caiu.",
    ended_protocol: "O host enviou algo que esta versão não entende. Confira com ele se vocês usam a mesma versão do v6cast.",
    ended_decoder: "O decodificador de vídeo parou. Conecte de novo.",
    sharing: "Compartilhando",
    monitor: "Monitor",
    window: "Janela",
    monitors: "Monitores",
    windows: "Janelas",
    dialog_note: "O sistema pergunta qual quando você começar.",
    confirm_monitor_title: "Compartilhar o monitor inteiro?",
    confirm_monitor_text: "Os espectadores passarão a ver tudo o que estiver no monitor, não só a janela.",
    confirm_monitor: "Compartilhar monitor",
    switching: "Trocando a fonte…",
    switching_dialog: "Escolha a nova fonte na janela do sistema.",
    switched: "Compartilhando {source}",
    sources_failed: "Não foi possível listar os monitores e as janelas. Atualize a lista para tentar de novo.",
    primary: "principal",
    minimized: "minimizada",
    quality: "Qualidade",
    frame_rate: "Quadros por segundo",
    audio_on: "Ligado",
    audio_off: "Desligado",
    token_auto: "Novo a cada sessão",
    token_fixed: "Token fixo",
    show: "Mostrar",
    hide: "Ocultar",
    copy: "Copiar convite",
    copied: "Copiado",
    copy_short: "Copiar",
    invite_send_hint: "Envie para quem vai assistir.",
    invite_address: "Endereço",
    address_auto: "Automático (IPv6 público)",
    address_public_v6: "IPv6 público",
    address_private_v6: "IPv6 privado",
    fixed_label: "Token fixo",
    preview_note: "A prévia do que é enviado aparece quando o compartilhamento começa.",
    preview_badge: "Preview",
    profile: "Perfil",
    sent_fps: "{fps} fps enviados",
    no_address: "Este computador não tem endereço IPv6 global: só espectadores neste computador podem conectar.",
    port_note: "Os espectadores entram pela porta UDP {port}: libere no firewall e no roteador.",
    start: "Começar a compartilhar",
    starting: "Iniciando…",
    starting_dialog: "Escolha o que compartilhar na janela do sistema.",
    stop: "Parar",
    live: "Ao vivo",
    border_note: "O Windows desenha uma borda amarela em volta da janela compartilhada.",
    stat_viewers: "Espectadores",
    stat_sent: "Enviado",
    stat_encoder: "Codificador",
    stat_target: "alvo",
    stat_loss: "Perda",
    viewers_none: "Ninguém assistindo ainda. Envie o convite.",
    joining: "entrando…",
    activity: "Atividade",
    joined: "{name} entrou",
    left: "{name} saiu",
    left_lost: "{name} perdeu a conexão",
    asked: "{name} pede {profile}",
    lowered: "O codificador não deu conta, então a qualidade baixou para {to}.",
    comes_back: "Ela volta sozinha quando houver folga.",
    raised: "O codificador voltou a dar conta: a qualidade subiu para {to}.",
    go_back: "Voltar para {from}",
    no_encoder: "Nenhum codificador funciona em {size}: nada é enviado. Escolha uma qualidade menor.",
    plan_system: "sistema",
    plan_app: "app da janela",
    plan_process: "app da janela",
    plan_none: "nenhum",
    silent_owner: "não foi possível ligar a janela a um aplicativo",
    silent_quiet: "o aplicativo não toca som",
    silent_no_sink: "não há dispositivo de saída",
    silent_unsupported: "indisponível nesta versão",
    silent_pipewire: "o PipeWire recusou o fluxo",
    silent_newer_windows: "o som de uma janela precisa do Windows 10 versão 2004 ou mais novo",
    silent_wasapi: "o áudio do Windows recusou o fluxo",
    err_needs_pipewire: "Esta versão não captura a tela: foi compilada sem PipeWire.",
    err_source_gone: "O monitor ou a janela escolhida não existe mais. Escolha outro.",
    err_capture: "Não foi possível iniciar a captura. Tente de novo.",
    err_port_in_use: "A porta UDP {port} está em uso. O v6cast já está compartilhando?",
    err_share_failed: "Não foi possível começar a compartilhar. Tente de novo.",
    capture_ended: "A captura parou: a janela compartilhada fechou, ou o sistema encerrou o compartilhamento.",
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
        const SAME_WORD: &[&str] = &["token", "monitor", "preview_badge"];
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
