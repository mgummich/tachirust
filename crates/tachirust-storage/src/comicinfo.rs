use quick_xml::de::from_str;
use quick_xml::escape::escape;
use serde::Deserialize;

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename = "ComicInfo", default)]
pub struct ComicInfo {
    #[serde(rename = "Title")]
    pub title: Option<String>,
    #[serde(rename = "Series")]
    pub series: Option<String>,
    #[serde(rename = "Number")]
    pub number: Option<String>,
    #[serde(rename = "Volume")]
    pub volume: Option<i32>,
    #[serde(rename = "Summary")]
    pub summary: Option<String>,
    #[serde(rename = "Writer")]
    pub writer: Option<String>,
    #[serde(rename = "Penciller")]
    pub penciller: Option<String>,
    #[serde(rename = "Genre")]
    pub genre: Option<String>,
    #[serde(rename = "PageCount")]
    pub page_count: Option<u32>,
    #[serde(rename = "Web")]
    pub web: Option<String>,
}

impl ComicInfo {
    #[must_use]
    pub fn parse_xml(xml: &str) -> Option<Self> {
        from_str(xml).ok()
    }

    #[must_use]
    pub fn to_xml(&self) -> String {
        let mut out = String::from(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
             <ComicInfo xmlns:xsd=\"http://www.w3.org/2001/XMLSchema\" \
             xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">\n",
        );

        push_opt_tag(&mut out, "Title", self.title.as_deref());
        push_opt_tag(&mut out, "Series", self.series.as_deref());
        push_opt_tag(&mut out, "Number", self.number.as_deref());
        if let Some(vol) = self.volume {
            push_opt_tag(&mut out, "Volume", Some(&vol.to_string()));
        }
        push_opt_tag(&mut out, "Summary", self.summary.as_deref());
        push_opt_tag(&mut out, "Writer", self.writer.as_deref());
        push_opt_tag(&mut out, "Penciller", self.penciller.as_deref());
        push_opt_tag(&mut out, "Genre", self.genre.as_deref());
        if let Some(pc) = self.page_count {
            push_opt_tag(&mut out, "PageCount", Some(&pc.to_string()));
        }
        push_opt_tag(&mut out, "Web", self.web.as_deref());

        out.push_str("</ComicInfo>\n");
        out
    }

    #[must_use]
    pub fn genres_vec(&self) -> Vec<String> {
        self.genre
            .as_deref()
            .map(|g| {
                g.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn push_opt_tag(buf: &mut String, tag: &str, val: Option<&str>) {
    if let Some(v) = val {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            buf.push_str("  <");
            buf.push_str(tag);
            buf.push('>');
            buf.push_str(&escape(trimmed));
            buf.push_str("</");
            buf.push_str(tag);
            buf.push_str(">\n");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_comic_info_with_xml_special_chars() {
        let info = ComicInfo {
            title: Some("Ch. 1 — Beginning & End <Special>".to_owned()),
            series: Some("Rust & Manga".to_owned()),
            number: Some("1.5".to_owned()),
            volume: Some(1),
            summary: Some("A \"clean-room\" tale.".to_owned()),
            writer: Some("Author A".to_owned()),
            penciller: Some("Artist B".to_owned()),
            genre: Some("Action, Sci-Fi".to_owned()),
            page_count: Some(24),
            web: Some("https://example.org/manga/1".to_owned()),
        };

        let xml = info.to_xml();
        let parsed = ComicInfo::parse_xml(&xml);
        assert_eq!(parsed, Some(info));
    }
}
