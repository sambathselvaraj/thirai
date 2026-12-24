use quick_xml::Reader;
use quick_xml::events::Event;

pub struct DidlOptions {
    pub title: String,
    pub url: String,
    pub mime_type: String,
    pub didl_class: String,
}

pub fn build_soap_envelope(body_inner: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
                     s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
           <s:Body>{body_inner}</s:Body>\
         </s:Envelope>"
    )
}

pub fn build_didl_lite(opts: &DidlOptions) -> String {
    let protocol_info = format!(
        "http-get:*:{}:{}",
        opts.mime_type,
        thirai_core::DLNA_LIVE_TS_FEATURES
    );
    format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
                    xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
                    xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\">\
           <item id=\"0\" parentID=\"-1\" restricted=\"1\">\
             <dc:title>{}</dc:title>\
             <upnp:class>{}</upnp:class>\
             <res protocolInfo=\"{}\">{}</res>\
           </item>\
         </DIDL-Lite>",
        xml_escape(&opts.title),
        xml_escape(&opts.didl_class),
        xml_escape(&protocol_info),
        xml_escape(&opts.url),
    )
}

pub fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

pub fn parse_transport_state(xml: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut in_state = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                let local = name.rsplit(':').next().unwrap_or(&name);
                in_state = local == "CurrentTransportState";
            }
            Ok(Event::End(_)) => in_state = false,
            Ok(Event::Text(e)) if in_state => {
                if let Ok(t) = e.unescape() {
                    return Some(t.into_owned());
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn didl_contains_dlna_flags_and_escaped_url() {
        let xml = build_didl_lite(&DidlOptions {
            title: "Screen & Audio".into(),
            url: "http://192.168.1.20:8080/s/tok/live.ts?a=1&b=2".into(),
            mime_type: "video/mpeg".into(),
            didl_class: "object.item.videoItem".into(),
        });
        assert!(xml.contains("Screen &amp; Audio"));
        assert!(xml.contains("DLNA.ORG_OP=00"));
        assert!(xml.contains("http://192.168.1.20:8080/s/tok/live.ts?a=1&amp;b=2"));
    }

    #[test]
    fn parses_get_transport_info_response() {
        let resp = r#"
        <s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
          <s:Body>
            <u:GetTransportInfoResponse xmlns:u="urn:schemas-upnp-org:service:AVTransport:1">
              <CurrentTransportState>PLAYING</CurrentTransportState>
              <CurrentTransportStatus>OK</CurrentTransportStatus>
            </u:GetTransportInfoResponse>
          </s:Body>
        </s:Envelope>"#;
        assert_eq!(parse_transport_state(resp).as_deref(), Some("PLAYING"));
    }

    proptest! {
        #[test]
        fn parse_transport_state_never_panics(s in ".*") {
            let _ = parse_transport_state(&s);
        }
    }
}
