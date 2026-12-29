use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(rename = "multistatus")]
pub struct Multistatus {
    #[serde(rename = "d:response", default)]
    pub responses: Vec<Response>,
}

#[derive(Debug, Deserialize)]
#[serde(rename = "d:response")]
pub struct Response {
    #[serde(rename = "d:href")]
    pub href: String,

    #[serde(rename = "d:propstat", default)]
    pub propstats: Vec<Propstat>,
}

impl Response {
    /// False for calendars in the trash bin.
    pub fn is_available(&self) -> bool {
        self.propstats.iter().all(|propstat| {
            let resource_type = propstat.prop.resourcetype.as_ref();
            resource_type.is_some_and(|kind| kind.calendar_deleted.is_none())
        })
    }
}

impl Multistatus {
    /// ETag and iCalendar data of the only object asked for.
    pub fn into_object(self) -> Option<(String, String)> {
        let propstats = self.responses.into_iter().flat_map(|r| r.propstats);
        propstats
            .filter_map(|propstat| propstat.prop.etag.zip(propstat.prop.calendar_data))
            .find(|(etag, _)| !etag.is_empty())
    }
}

// --------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename = "d:propstat")]
pub struct Propstat {
    #[serde(rename = "d:prop")]
    pub prop: Prop,
}

// --------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename = "d:prop")]
pub struct Prop {
    #[serde(rename = "d:resourcetype", default)]
    pub resourcetype: Option<ResourceType>,

    #[serde(rename = "d:getetag", default)]
    pub etag: Option<String>,

    #[serde(rename = "cal:calendar-data", default)]
    pub calendar_data: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename = "d:resourcetype")]
pub struct ResourceType {
    #[serde(rename = "x1:deleted-calendar")]
    pub calendar_deleted: Option<Empty>,
}

#[derive(Debug, Deserialize)]
pub struct Empty;
