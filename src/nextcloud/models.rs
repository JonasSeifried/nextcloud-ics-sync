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
}

#[derive(Debug, Deserialize)]
#[serde(rename = "d:resourcetype")]
pub struct ResourceType {
    #[serde(rename = "x1:deleted-calendar")]
    pub calendar_deleted: Option<Empty>,
}

#[derive(Debug, Deserialize)]
pub struct Empty;
