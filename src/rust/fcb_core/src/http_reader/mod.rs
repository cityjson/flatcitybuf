//! HTTP reader for FlatCityBuf files
//!
//! This module contains HTTP range request patterns and streaming functionality
//! derived from FlatGeobuf (https://github.com/flatgeobuf/flatgeobuf)
//! Licensed under BSD 2-Clause License, Copyright (c) 2018-2024, Björn Harrtell and contributors

use crate::deserializer::to_cj_feature;
use crate::{add_indices_to_multi_memory_index, build_query, fb::*, AttrQuery};

use crate::error::{Error, Result};
use crate::packed_rtree::Query;
use crate::reader::city_buffer::FcbBuffer;
use crate::static_btree::{FixedStringKey, Float, KeyType, Operator};
use crate::{
    check_magic_bytes, size_prefixed_root_as_city_feature, HEADER_MAX_BUFFER_SIZE,
    HEADER_SIZE_SIZE, MAGIC_BYTES_SIZE,
};
use byteorder::{ByteOrder, LittleEndian};
use bytes::{BufMut, Bytes, BytesMut};
use chrono::{DateTime, Utc};
use cjseq::CityJSONFeature;
use http_range_client::BufferedHttpRangeClient;
use http_range_client::{AsyncBufferedHttpRangeClient, AsyncHttpRangeClient};
use log::debug;
use reqwest;

use crate::packed_rtree::{http::HttpRange, http::HttpSearchResultItem, NodeItem, PackedRTree};
use crate::static_btree::{
    http::HttpRange as AttrHttpRange, http::HttpSearchResultItem as AttrHttpSearchResultItem,
};
use crate::static_btree::{HttpIndex, HttpMultiIndex};
use std::collections::HashMap;
use std::collections::VecDeque;
use std::ops::Range;
use tracing::trace;

#[cfg(test)]
mod mock_http_range_client;

// The largest request we'll speculatively make.
// If a single huge feature requires, we'll necessarily exceed this limit.
const DEFAULT_HTTP_FETCH_SIZE: usize = 1_048_576; // 1MB
/// Selected features closer together than this are fetched in one request,
/// the bytes between them included.
const COMBINE_REQUEST_THRESHOLD: usize = 256 * 1024;
/// How many bytes to ask for when a selected feature's length is not known
/// and no feature of the selection has been read yet.
const FIRST_FEATURE_SIZE_GUESS: usize = 16 * 1024;

/// FlatCityBuf dataset HTTP reader
pub struct HttpFcbReader<T: AsyncHttpRangeClient + Send + Sync> {
    client: AsyncBufferedHttpRangeClient<T>,
    // feature reading requires header access, therefore
    // header_buf is included in the FcbBuffer struct.
    fbs: FcbBuffer,
}

pub struct AsyncFeatureIter<T: AsyncHttpRangeClient + Send + Sync> {
    client: AsyncBufferedHttpRangeClient<T>,
    // feature reading requires header access, therefore
    // header_buf is included in the FcbBuffer struct.
    fbs: FcbBuffer,
    /// Which features to iterate
    selection: FeatureSelection,
    /// Number of selected features
    count: usize,
}

impl HttpFcbReader<reqwest::Client> {
    pub async fn open(url: &str) -> Result<HttpFcbReader<reqwest::Client>> {
        let client = BufferedHttpRangeClient::new(url);
        Self::_open(client).await
    }
}

impl<T: AsyncHttpRangeClient + Send + Sync> HttpFcbReader<T> {
    pub async fn new(client: AsyncBufferedHttpRangeClient<T>) -> Result<HttpFcbReader<T>> {
        Self::_open(client).await
    }

    async fn _open(mut client: AsyncBufferedHttpRangeClient<T>) -> Result<HttpFcbReader<T>> {
        // Because we use a buffered HTTP reader, anything extra we fetch here can
        // be utilized to skip subsequent fetches.
        // Immediately following the header is the optional spatial index, we deliberately fetch
        // a small part of that to skip subsequent requests
        let prefetch_index_bytes: usize = {
            // The actual branching factor will be in the header, but since we don't have the header
            // yet we guess. The consequence of getting this wrong isn't catastrophic, it just means
            // we may be fetching slightly more than we need or that we make an extra request later.
            let assumed_branching_factor = PackedRTree::DEFAULT_NODE_SIZE as usize;

            // NOTE: each layer is exponentially larger
            let prefetched_layers: u32 = 3;

            (0..prefetched_layers)
                .map(|i| assumed_branching_factor.pow(i) * std::mem::size_of::<NodeItem>())
                .sum()
        };

        // In reality, the header is probably less than half this size, but better to overshoot and
        // fetch an extra kb rather than have to issue a second request.
        let assumed_header_size = 2024;
        let min_req_size = assumed_header_size + prefetch_index_bytes;
        client.set_min_req_size(min_req_size);
        let mut read_bytes = 0;
        let bytes = client.get_range(read_bytes, MAGIC_BYTES_SIZE).await?; // to get magic bytes
        if !check_magic_bytes(bytes) {
            return Err(Error::MissingMagicBytes);
        }

        read_bytes += MAGIC_BYTES_SIZE;
        let mut bytes = BytesMut::from(client.get_range(read_bytes, HEADER_SIZE_SIZE).await?);
        read_bytes += HEADER_SIZE_SIZE;

        let header_size = LittleEndian::read_u32(&bytes) as usize;
        if header_size > HEADER_MAX_BUFFER_SIZE || header_size < 8 {
            // minimum size check avoids panic in FlatBuffers header decoding
            return Err(Error::IllegalHeaderSize(header_size));
        }

        bytes.put(client.get_range(read_bytes, header_size).await?);
        read_bytes += header_size;

        let header_buf = bytes.to_vec();

        // verify flatbuffer
        let _header = size_prefixed_root_as_header(&header_buf)?;

        Ok(HttpFcbReader {
            client,
            fbs: FcbBuffer {
                header_buf,
                features_buf: Vec::new(),
            },
        })
    }

    pub fn header(&self) -> Header {
        self.fbs.header()
    }
    fn header_len(&self) -> usize {
        MAGIC_BYTES_SIZE + self.fbs.header_buf.len()
    }

    fn rtree_index_size(&self) -> usize {
        let header = self.fbs.header();
        let feat_count = header.features_count() as usize;
        if header.index_node_size() > 0 && feat_count > 0 {
            PackedRTree::index_size(feat_count, header.index_node_size())
        } else {
            0
        }
    }

    fn attr_index_size(&self) -> usize {
        let header = self.fbs.header();
        header
            .attribute_index()
            .map(|attr_index| {
                attr_index
                    .iter()
                    .try_fold(0, |acc, ai| {
                        let len = ai.length() as usize;
                        if len > usize::MAX - acc {
                            Err(Error::AttributeIndexSizeOverflow)
                        } else {
                            Ok(acc + len)
                        }
                    }) // sum of all attribute index lengths
                    .unwrap_or(0)
            })
            .unwrap_or(0)
    }

    fn index_size(&self) -> usize {
        self.rtree_index_size() + self.attr_index_size()
    }

    /// Select all features.
    pub async fn select_all(self) -> Result<AsyncFeatureIter<T>> {
        let header = self.fbs.header();
        let count = header.features_count();
        let index_size = self.index_size() as usize;
        // Skip index
        let feature_base = self.header_len() + index_size;
        Ok(AsyncFeatureIter {
            client: self.client,
            fbs: self.fbs,
            selection: FeatureSelection::SelectAll(SelectAll {
                features_left: count,
                pos: feature_base,
            }),
            count: count as usize,
        })
    }
    /// A page of [`HttpFcbReader::select_all`]: `limit` features from the
    /// `offset`-th one on, in file order, found through the leaves of the
    /// R-tree without fetching the features before the page.
    /// `features_count()` on the returned iterator is the number of features
    /// in the file. A file without an R-tree is [`Error::NoIndex`].
    pub async fn select_all_paged(
        mut self,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<AsyncFeatureIter<T>> {
        let header = self.fbs.header();
        if header.index_node_size() == 0 || header.features_count() == 0 {
            return Err(Error::NoIndex);
        }
        let count = header.features_count() as usize;
        let index_node_size = header.index_node_size();
        let header_len = self.header_len();
        let attr_index_size = self.attr_index_size() as usize;
        let start = offset.unwrap_or(0);
        let page_list = PackedRTree::http_leaf_items(
            &mut self.client,
            header_len,
            attr_index_size,
            count,
            index_node_size,
            start..start.saturating_add(limit.unwrap_or(usize::MAX)),
        )
        .await?;
        // The same threshold as a bbox query: neighbouring features of a page
        // are fetched in one request.
        let feature_batches = FeatureBatch::make_batches(page_list, 256 * 1024).await?;
        Ok(AsyncFeatureIter {
            client: self.client,
            fbs: self.fbs,
            selection: FeatureSelection::SelectBbox(SelectBbox { feature_batches }),
            count,
        })
    }

    /// Select features within a bounding box.
    pub async fn select_query(mut self, query: Query) -> Result<AsyncFeatureIter<T>> {
        self.select_query_paged(query, None, None).await
    }

    /// Select features within a bounding box with optional pagination.
    /// If `limit`/`offset` are provided, only a page of features is returned while
    /// `features_count()` on the returned iterator still reflects the total number of matches.
    pub async fn select_query_paged(
        mut self,
        query: Query,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<AsyncFeatureIter<T>> {
        // Read R-Tree index and build filter for features within bbox
        let header = self.fbs.header();
        if header.index_node_size() == 0 || header.features_count() == 0 {
            return Err(Error::NoIndex);
        }
        let count = header.features_count() as usize;
        // The R-tree branching factor is a per-file property: traversing with
        // the compile-time default instead walks the wrong node ranges.
        let index_node_size = header.index_node_size();
        let header_len = self.header_len();

        // request up to this many extra bytes if it means we can eliminate an extra request
        let combine_request_threshold = COMBINE_REQUEST_THRESHOLD;
        let attr_index_size = self.attr_index_size() as usize;
        let list = PackedRTree::http_stream_search(
            &mut self.client,
            header_len,
            attr_index_size,
            count,
            index_node_size,
            query,
            combine_request_threshold,
        )
        .await?;
        debug_assert!(
            list.windows(2)
                .all(|w| w[0].range.start() < w[1].range.start()),
            "Since the tree is traversed breadth first, list should be sorted by construction."
        );

        let total_count = list.len();

        // Apply pagination
        let start = offset.unwrap_or(0).min(total_count);
        let end = match limit {
            Some(l) => start.saturating_add(l).min(total_count),
            None => total_count,
        };
        let page_list: Vec<_> = if start < end {
            list.into_iter().skip(start).take(end - start).collect()
        } else {
            Vec::new()
        };

        let feature_batches =
            FeatureBatch::make_batches(page_list, combine_request_threshold).await?;
        let selection = FeatureSelection::SelectBbox(SelectBbox { feature_batches });
        Ok(AsyncFeatureIter {
            client: self.client,
            fbs: self.fbs,
            selection,
            count: total_count,
        })
    }

    /// This method uses the attribute index section to find matching feature offsets.
    /// It then groups (batches) the remote feature ranges in order to reduce IO overhead.
    pub async fn select_attr_query(mut self, query: &AttrQuery) -> Result<AsyncFeatureIter<T>> {
        self.select_attr_query_paged(query, None, None).await
    }

    /// Attribute query with optional pagination where the iterator returns only the requested page,
    /// while `features_count()` reflects the total number of matches.
    pub async fn select_attr_query_paged(
        mut self,
        query: &AttrQuery,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<AsyncFeatureIter<T>> {
        let header = self.fbs.header();
        let header_len = self.header_len();
        // Assume the header provides rtree and attribute index sizes.

        // file structure:
        // magic_bytes + header + rtree_index + attr_index1 + attr_index2 + ... + features
        let rtree_index_size = self.rtree_index_size() as usize;
        let attr_index_size = self.attr_index_size() as usize;
        let attr_index_begin = header_len + rtree_index_size;
        let feature_begin = header_len + rtree_index_size + attr_index_size;

        let attr_index_entries = header
            .attribute_index()
            .ok_or_else(|| Error::AttributeIndexNotFound)?;
        let mut attr_index_entries = attr_index_entries.iter().collect::<Vec<_>>();
        let columns: Vec<Column> = header
            .columns()
            .ok_or_else(|| Error::NoColumnsInHeader)?
            .iter()
            .collect();
        attr_index_entries.sort_by_key(|attr_info| attr_info.index());

        // Build the query
        let query = build_query(&query);

        // Create a StreamableMultiIndex from HTTP range requests
        let mut http_multi_index = HttpMultiIndex::new();

        let mut current_index_begin = attr_index_begin;
        for attr_info in attr_index_entries.iter() {
            Self::add_indices_to_multi_http_index(
                &mut http_multi_index,
                &columns,
                attr_info,
                current_index_begin,
                feature_begin,
            )?;
            current_index_begin += attr_info.length() as usize;
        }

        let mut result = http_multi_index
            .query(&mut self.client, &query.conditions)
            .await?;

        // Match the local reader: page in physical feature order, not index-key order.
        result.sort_by_key(|item| item.range.start());
        result.dedup_by_key(|item| item.range.start());
        let total_count = result.len();

        // Apply pagination to attribute query results
        let start = offset.unwrap_or(0).min(total_count);
        let end = match limit {
            Some(l) => start.saturating_add(l).min(total_count),
            None => total_count,
        };
        let paged_iter: Vec<_> = if start < end {
            result.into_iter().skip(start).take(end - start).collect()
        } else {
            Vec::new()
        };

        let feature_starts = paged_iter.into_iter().map(|item| item.range.start());

        Ok(AsyncFeatureIter {
            client: self.client,
            fbs: self.fbs,
            selection: FeatureSelection::SelectAttr(SelectAttr::new(
                feature_starts,
                COMBINE_REQUEST_THRESHOLD,
            )),
            count: total_count,
        })
    }

    pub fn add_indices_to_multi_http_index<C: AsyncHttpRangeClient + Send + Sync>(
        multi_index: &mut HttpMultiIndex<C>,
        columns: &[Column],
        attr_info: &AttributeIndex,
        index_begin: usize,
        feature_begin: usize,
    ) -> Result<()> {
        if let Some(col) = columns.iter().find(|col| col.index() == attr_info.index()) {
            // TODO: now it assuming to add all indices to the multi_index. However, we should only add the indices that are used in the query. To do that, we need to change the implementation of StreamMultiIndex. Current StreamMultiIndex's `add_index` method assumes that all indices are added to the multi_index. We'll change it to take Range<usize> as an argument.
            match col.type_() {
                ColumnType::Int => {
                    let index = HttpIndex::<i32>::new(
                        attr_info.num_unique_items() as usize,
                        attr_info.branching_factor(),
                        index_begin,
                        feature_begin,
                        1024 * 1024, // combine_request_threshold
                    );
                    multi_index.add_index(col.name().to_string(), index);
                }
                ColumnType::Float => {
                    let index = HttpIndex::<Float<f32>>::new(
                        attr_info.num_unique_items() as usize,
                        attr_info.branching_factor(),
                        index_begin,
                        feature_begin,
                        1024 * 1024, // combine_request_threshold
                    );
                    multi_index.add_index(col.name().to_string(), index);
                }
                ColumnType::Double => {
                    let index = HttpIndex::<Float<f64>>::new(
                        attr_info.num_unique_items() as usize,
                        attr_info.branching_factor(),
                        index_begin,
                        feature_begin,
                        1024 * 1024, // combine_request_threshold
                    );
                    multi_index.add_index(col.name().to_string(), index);
                }
                ColumnType::String => {
                    let index = HttpIndex::<FixedStringKey<50>>::new(
                        attr_info.num_unique_items() as usize,
                        attr_info.branching_factor(),
                        index_begin,
                        feature_begin,
                        1024 * 1024, // combine_request_threshold
                    );
                    multi_index.add_index(col.name().to_string(), index);
                }

                ColumnType::Bool => {
                    let index = HttpIndex::<bool>::new(
                        attr_info.num_unique_items() as usize,
                        attr_info.branching_factor(),
                        index_begin,
                        feature_begin,
                        1024 * 1024, // combine_request_threshold
                    );
                    multi_index.add_index(col.name().to_string(), index);
                }
                ColumnType::DateTime => {
                    let index = HttpIndex::<DateTime<Utc>>::new(
                        attr_info.num_unique_items() as usize,
                        attr_info.branching_factor(),
                        index_begin,
                        feature_begin,
                        1024 * 1024, // combine_request_threshold
                    );
                    multi_index.add_index(col.name().to_string(), index);
                }
                ColumnType::Short => {
                    let index = HttpIndex::<i16>::new(
                        attr_info.num_unique_items() as usize,
                        attr_info.branching_factor(),
                        index_begin,
                        feature_begin,
                        1024 * 1024, // combine_request_threshold
                    );
                    multi_index.add_index(col.name().to_string(), index);
                }
                ColumnType::UShort => {
                    let index = HttpIndex::<u16>::new(
                        attr_info.num_unique_items() as usize,
                        attr_info.branching_factor(),
                        index_begin,
                        feature_begin,
                        1024 * 1024, // combine_request_threshold
                    );
                    multi_index.add_index(col.name().to_string(), index);
                }
                ColumnType::UInt => {
                    let index = HttpIndex::<u32>::new(
                        attr_info.num_unique_items() as usize,
                        attr_info.branching_factor(),
                        index_begin,
                        feature_begin,
                        1024 * 1024, // combine_request_threshold
                    );
                    multi_index.add_index(col.name().to_string(), index);
                }
                ColumnType::Long => {
                    let index = HttpIndex::<i64>::new(
                        attr_info.num_unique_items() as usize,
                        attr_info.branching_factor(),
                        index_begin,
                        feature_begin,
                        1024 * 1024, // combine_request_threshold
                    );
                    multi_index.add_index(col.name().to_string(), index);
                }
                ColumnType::ULong => {
                    let index = HttpIndex::<u64>::new(
                        attr_info.num_unique_items() as usize,
                        attr_info.branching_factor(),
                        index_begin,
                        feature_begin,
                        1024 * 1024, // combine_request_threshold
                    );
                    multi_index.add_index(col.name().to_string(), index);
                }
                // Byte is stored as u8 by the writer; see reader/attr_query.rs.
                ColumnType::Byte => {
                    let index = HttpIndex::<u8>::new(
                        attr_info.num_unique_items() as usize,
                        attr_info.branching_factor(),
                        index_begin,
                        feature_begin,
                        1024 * 1024, // combine_request_threshold
                    );
                    multi_index.add_index(col.name().to_string(), index);
                }
                ColumnType::UByte => {
                    let index = HttpIndex::<u8>::new(
                        attr_info.num_unique_items() as usize,
                        attr_info.branching_factor(),
                        index_begin,
                        feature_begin,
                        1024 * 1024, // combine_request_threshold
                    );
                    multi_index.add_index(col.name().to_string(), index);
                }

                _ => {
                    println!("Unsupported column type: {:?}", col.type_());
                    return Err(Error::UnsupportedColumnType(col.name().to_string()));
                }
            }
        }
        Ok(())
    }
}

impl<T: AsyncHttpRangeClient + Send + Sync> AsyncFeatureIter<T> {
    pub fn header(&self) -> Header {
        self.fbs.header()
    }
    /// Number of selected features (might be unknown)
    pub fn features_count(&self) -> Option<usize> {
        if self.count > 0 {
            Some(self.count)
        } else {
            None
        }
    }
    /// Read next feature
    pub async fn next(&mut self) -> Result<Option<&FcbBuffer>> {
        let Some(buffer) = self.selection.next_feature_buffer(&mut self.client).await? else {
            return Ok(None);
        };

        // Not zero-copy
        self.fbs.features_buf = buffer.to_vec();
        // verify flatbuffer
        let _feature = size_prefixed_root_as_city_feature(&self.fbs.features_buf)?;
        Ok(Some(&self.fbs))
    }
    /// Return current feature
    pub fn cur_feature(&self) -> &FcbBuffer {
        &self.fbs
    }

    pub fn cur_cj_feature(&self) -> Result<CityJSONFeature> {
        let cj_feature = to_cj_feature(
            self.cur_feature().feature(),
            self.header().columns(),
            self.header().semantic_columns(),
        )?;
        Ok(cj_feature)
    }
}

enum FeatureSelection {
    SelectAll(SelectAll),
    SelectBbox(SelectBbox),
    SelectAttr(SelectAttr),
}

impl FeatureSelection {
    async fn next_feature_buffer<T: AsyncHttpRangeClient>(
        &mut self,
        client: &mut AsyncBufferedHttpRangeClient<T>,
    ) -> Result<Option<Bytes>> {
        match self {
            FeatureSelection::SelectAll(select_all) => select_all.next_buffer(client).await,
            FeatureSelection::SelectBbox(select_bbox) => select_bbox.next_buffer(client).await,
            FeatureSelection::SelectAttr(select_attr) => select_attr.next_buffer(client).await,
        }
    }
}

struct SelectAll {
    /// Features left
    features_left: u64,

    /// How many bytes into the file we've read so far
    pos: usize,
}

impl SelectAll {
    async fn next_buffer<T: AsyncHttpRangeClient>(
        &mut self,
        client: &mut AsyncBufferedHttpRangeClient<T>,
    ) -> Result<Option<Bytes>> {
        client.min_req_size(DEFAULT_HTTP_FETCH_SIZE);

        if self.features_left == 0 {
            return Ok(None);
        }
        self.features_left -= 1;

        let mut feature_buffer = BytesMut::from(client.get_range(self.pos, 4).await?);
        self.pos += 4;
        let feature_size = LittleEndian::read_u32(&feature_buffer) as usize;
        feature_buffer.put(client.get_range(self.pos, feature_size).await?);
        self.pos += feature_size;

        Ok(Some(feature_buffer.freeze()))
    }
}

struct SelectBbox {
    /// Selected features
    feature_batches: Vec<FeatureBatch>,
}

impl SelectBbox {
    async fn next_buffer<T: AsyncHttpRangeClient>(
        &mut self,
        client: &mut AsyncBufferedHttpRangeClient<T>,
    ) -> Result<Option<Bytes>> {
        let mut next_buffer = None;
        while next_buffer.is_none() {
            let Some(feature_batch) = self.feature_batches.last_mut() else {
                break;
            };
            let Some(buffer) = feature_batch.next_buffer(client).await? else {
                // done with this batch
                self.feature_batches
                    .pop()
                    .expect("already asserted feature_batches was non-empty");
                continue;
            };
            next_buffer = Some(buffer)
        }

        Ok(next_buffer)
    }
}

struct FeatureBatch {
    /// The byte location of each feature within the file
    feature_ranges: VecDeque<HttpRange>,
}

impl FeatureBatch {
    async fn make_batches(
        feature_ranges: Vec<HttpSearchResultItem>,
        combine_request_threshold: usize,
    ) -> Result<Vec<Self>> {
        let mut batched_ranges = vec![];

        for search_result_item in feature_ranges.into_iter() {
            let Some(latest_batch) = batched_ranges.last_mut() else {
                let mut new_batch = VecDeque::new();
                new_batch.push_back(search_result_item.range);
                batched_ranges.push(new_batch);
                continue;
            };

            let previous_item = latest_batch.back().expect("we never push an empty batch");

            let HttpRange::Range(Range { end: prev_end, .. }) = previous_item else {
                debug_assert!(false, "This shouldn't happen. Only the very last feature is expected to have an unknown length");
                let mut new_batch = VecDeque::new();
                new_batch.push_back(search_result_item.range);
                batched_ranges.push(new_batch);
                continue;
            };

            let wasted_bytes = search_result_item.range.start() - prev_end;
            if wasted_bytes < combine_request_threshold {
                latest_batch.push_back(search_result_item.range)
            } else {
                debug!("creating a new request for batch rather than wasting {wasted_bytes} bytes");
                let mut new_batch = VecDeque::new();
                new_batch.push_back(search_result_item.range);
                batched_ranges.push(new_batch);
            }
        }

        let mut batches: Vec<_> = batched_ranges.into_iter().map(FeatureBatch::new).collect();
        batches.reverse();
        Ok(batches)
    }

    fn new(feature_ranges: VecDeque<HttpRange>) -> Self {
        Self { feature_ranges }
    }

    /// When fetching new data, how many bytes should we fetch at once.
    /// It was computed based on the specific feature ranges of the batch
    /// to optimize number of requests vs. wasted bytes vs. resident memory
    fn request_size(&self) -> usize {
        let Some(first) = self.feature_ranges.front() else {
            return 0;
        };
        let Some(last) = self.feature_ranges.back() else {
            return 0;
        };

        // `last.length()` should only be None if this batch includes the final feature
        // in the dataset. Since we can't infer its actual length, we'll fetch only
        // the first 4 bytes of that feature buffer, which will tell us the actual length
        // of the feature buffer for the subsequent request.
        let last_feature_length = last.length().unwrap_or(4);

        let covering_range = first.start()..last.start() + last_feature_length;

        covering_range
            .len()
            // Since it's all held in memory, don't fetch more than DEFAULT_HTTP_FETCH_SIZE at a time
            // unless necessary.
            .min(DEFAULT_HTTP_FETCH_SIZE)
    }

    async fn next_buffer<T: AsyncHttpRangeClient>(
        &mut self,
        client: &mut AsyncBufferedHttpRangeClient<T>,
    ) -> Result<Option<Bytes>> {
        let request_size = self.request_size();
        client.set_min_req_size(request_size);
        let Some(feature_range) = self.feature_ranges.pop_front() else {
            return Ok(None);
        };

        let mut pos = feature_range.start();
        let mut feature_buffer = BytesMut::from(client.get_range(pos, 4).await?);
        pos += 4;
        let feature_size = LittleEndian::read_u32(&feature_buffer) as usize;
        feature_buffer.put(client.get_range(pos, feature_size).await?);

        Ok(Some(feature_buffer.freeze()))
    }
}

/// The features an attribute query selected, in file order.
///
/// The attribute index gives where each feature starts and not how long it
/// is. Features that start within the combine threshold of one another form
/// a batch, read through one buffer that spans from the first start to the
/// last. The request that reaches a batch's last feature, which for a feature
/// on its own is the only one, asks for a guess at that feature's length as
/// well, so that a feature no longer than the guess costs no request of its
/// own. A longer one is completed with exactly the bytes it lacks.
struct SelectAttr {
    /// Batches of feature starts, the next one to read last.
    batches: Vec<VecDeque<usize>>,
    /// The bytes and the number of the features read so far.
    read_bytes: usize,
    read_count: usize,
}

impl SelectAttr {
    /// `feature_starts` are ascending byte offsets in the file.
    fn new(feature_starts: impl Iterator<Item = usize>, combine_request_threshold: usize) -> Self {
        let mut batches: Vec<VecDeque<usize>> = Vec::new();
        for start in feature_starts {
            match batches.last_mut() {
                Some(batch)
                    if batch
                        .back()
                        .is_some_and(|prev| start - prev < combine_request_threshold) =>
                {
                    batch.push_back(start)
                }
                _ => batches.push(VecDeque::from([start])),
            }
        }
        batches.reverse();
        Self {
            batches,
            read_bytes: 0,
            read_count: 0,
        }
    }

    /// A guess at the length of a feature not read yet: twice the mean of
    /// those this selection has read, and never more than the bytes a
    /// combined request may waste between two features.
    fn feature_size_guess(&self) -> usize {
        if self.read_count == 0 {
            return FIRST_FEATURE_SIZE_GUESS;
        }
        (2 * self.read_bytes / self.read_count).min(COMBINE_REQUEST_THRESHOLD)
    }

    async fn next_buffer<T: AsyncHttpRangeClient>(
        &mut self,
        client: &mut AsyncBufferedHttpRangeClient<T>,
    ) -> Result<Option<Bytes>> {
        let guess = self.feature_size_guess();
        let (start, is_last_of_batch) = loop {
            let Some(batch) = self.batches.last_mut() else {
                return Ok(None);
            };
            let (Some(&first), Some(&last)) = (batch.front(), batch.back()) else {
                self.batches.pop();
                continue;
            };
            // To the batch's last start, and past it by the guess at that
            // feature's length.
            client.set_min_req_size((last - first + 4 + guess).min(DEFAULT_HTTP_FETCH_SIZE));
            batch.pop_front();
            break (first, batch.is_empty());
        };
        let mut feature_buffer = BytesMut::from(client.get_range(start, 4).await?);
        let feature_size = LittleEndian::read_u32(&feature_buffer) as usize;
        if is_last_of_batch {
            // Nothing after this feature is wanted: if the guess fell short,
            // ask for the rest of the feature and no more.
            client.set_min_req_size(0);
        }
        feature_buffer.put(client.get_range(start + 4, feature_size).await?);
        self.read_bytes += feature_buffer.len();
        self.read_count += 1;
        Ok(Some(feature_buffer.freeze()))
    }
}

#[cfg(test)]
mod index_node_size_tests {
    //! The HTTP spatial path must traverse the R-tree with the branching
    //! factor recorded in the header, not the compile-time default.
    //!
    //! These tests live inside the crate because `mock_from_file` (and the
    //! `MockHttpRangeClient` it returns a reader over) is `#[cfg(test)]`-only
    //! and therefore unreachable from `tests/`.

    use super::*;
    use crate::http_reader::mock_http_range_client::MockHttpRangeClient;
    use std::path::PathBuf;

    /// A fixture from the shared conformance corpus, resolved from the crate
    /// root so the test does not depend on the process working directory.
    fn conformance_fixture(name: &str) -> String {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../../conformance")
            .join(name)
            .to_str()
            .expect("fixture path is valid UTF-8")
            .to_string()
    }

    async fn feature_ids(iter: &mut AsyncFeatureIter<MockHttpRangeClient>) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        while let Some(feature) = iter.next().await? {
            ids.push(feature.cj_feature()?.id);
        }
        Ok(ids)
    }

    /// `appearance_depths_node8.fcb` holds 12 features at node size 8, so its
    /// level bounds are `[12, 2, 1]` — three levels and two sibling leaf
    /// ranges. Read with the default node size 16 the same 12 features imply
    /// `[12, 1]`, a different node count and different level boundaries, so a
    /// hardcoded 16 walks the wrong ranges.
    ///
    /// The oracle is `select_all`, which never touches the R-tree: a bbox
    /// covering the whole extent must return exactly the same feature set.
    #[tokio::test]
    async fn http_spatial_query_honours_header_index_node_size() -> Result<()> {
        let path = conformance_fixture("appearance_depths_node8.fcb");

        let (reader, _stats) = HttpFcbReader::mock_from_file(&path).await?;
        let (node_size, feature_count, minx, miny, maxx, maxy) = {
            let header = reader.header();
            let extent = header
                .geographical_extent()
                .expect("fixture carries a geographical extent");
            (
                header.index_node_size(),
                header.features_count() as usize,
                extent.min().x(),
                extent.min().y(),
                extent.max().x(),
                extent.max().y(),
            )
        };
        assert_eq!(
            node_size, 8,
            "fixture must have a NON-default node size, else a hardcoded 16 passes vacuously"
        );
        assert_eq!(feature_count, 12);

        // Oracle: the full feature set, read sequentially without the R-tree.
        let (all_reader, _stats) = HttpFcbReader::mock_from_file(&path).await?;
        let mut all_iter = all_reader.select_all().await?;
        let mut expected_ids = feature_ids(&mut all_iter).await?;
        expected_ids.sort();
        assert_eq!(expected_ids.len(), feature_count);

        let mut query_iter = reader
            .select_query(Query::BBox(minx, miny, maxx, maxy))
            .await?;
        assert_eq!(query_iter.features_count(), Some(feature_count));
        let mut hit_ids = feature_ids(&mut query_iter).await?;
        assert_eq!(
            hit_ids
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            hit_ids.len(),
            "a spatial query must return a set, not duplicates"
        );
        hit_ids.sort();
        assert_eq!(hit_ids, expected_ids);
        Ok(())
    }
}

//TODO: Fix this test. It's failling bc of the mock client and payload cache.
// #[cfg(test)]
// mod tests {
//     use std::{path::PathBuf, str::FromStr};

//     use cjseq::CityJSONFeature;
//     use static_btree::{FixedStringKey, Float, KeyType, Operator};

//     use crate::error::Result;
//     use crate::HttpFcbReader;

//     #[tokio::test]
//     async fn fcb_http_reader_test() -> Result<()> {
//         #[derive(Debug)]
//         struct QueryTestCase {
//             test_name: &'static str,
//             query: Vec<(String, Operator, KeyType)>,
//             expected_count: usize,
//             validator: fn(&CityJSONFeature) -> bool,
//         }

//         let test_cases = vec![
//                     // Test case: Expect one matching feature with b3_h_dak_50p > 2.0 and matching identificatie.
//                     QueryTestCase {
//                         test_name: "test_attr_index_multiple_queries: b3_h_dak_50p > 2.0 and identificatie == NL.IMBAG.Pand.0503100000012869",
//                         query: vec![
//                             (
//                                 "b3_h_dak_50p".to_string(),
//                                 Operator::Gt,
//                                 KeyType::Float64(Float::<f64>(2.0)),
//                             ),
//                             (
//                                 "identificatie".to_string(),
//                                 Operator::Eq,
//                                 KeyType::StringKey50(FixedStringKey::from_str(
//                                     "NL.IMBAG.Pand.0503100000012869",
//                                 )),
//                             ),
//                         ],
//                         expected_count: 1,
//                         validator: |feature: &CityJSONFeature| {
//                             let mut valid_b3 = false;
//                             let mut valid_ident = false;
//                             for co in feature.city_objects.values() {
//                                 if let Some(attrs) = &co.attributes {
//                                     if let Some(val) = attrs.get("b3_h_dak_50p") {
//                                         if val.as_f64().unwrap() > 2.0 {
//                                             valid_b3 = true;
//                                         }
//                                     }
//                                     if let Some(ident) = attrs.get("identificatie") {
//                                         if ident.as_str().unwrap() == "NL.IMBAG.Pand.0503100000012869" {
//                                             valid_ident = true;
//                                         }
//                                     }
//                                 }
//                             }
//                             valid_b3 && valid_ident
//                         },
//                     },
//                     // Test case: Expect zero features where tijdstipregistratie is before 2008-01-01.
//                     QueryTestCase {
//                         test_name: "test_attr_index_multiple_queries: tijdstipregistratie < 2008-01-01",
//                         query: vec![(
//                             "tijdstipregistratie".to_string(),
//                             Operator::Lt,
//                             KeyType::DateTime(chrono::DateTime::<chrono::Utc>::from_str(
//                                 "2008-01-01T00:00:00Z",
//                             )
//                             .unwrap()),
//                         )],
//                         expected_count: 0,
//                         validator: |feature: &CityJSONFeature| {
//                             let mut valid_tijdstip = true;
//                             let query_tijdstip = chrono::NaiveDate::from_ymd(2008, 1, 1).and_hms(0, 0, 0);
//                             for co in feature.city_objects.values() {
//                                 if let Some(attrs) = &co.attributes {
//                                     if let Some(val) = attrs.get("tijdstipregistratie") {
//                                         let val_tijdstip = chrono::NaiveDateTime::parse_from_str(
//                                             val.as_str().unwrap(),
//                                             "%Y-%m-%dT%H:%M:%S",
//                                         )
//                                         .unwrap();
//                                         if val_tijdstip < query_tijdstip {
//                                             valid_tijdstip = false;
//                                         }
//                                     }
//                                 }
//                             }
//                             valid_tijdstip
//                         },
//                     },
//                     // Test case: Expect zero features where tijdstipregistratie is after 2008-01-01.
//                     QueryTestCase {
//                         test_name: "test_attr_index_multiple_queries: tijdstipregistratie > 2008-01-01",
//                         query: vec![(
//                             "tijdstipregistratie".to_string(),
//                             Operator::Gt,
//                             KeyType::DateTime(chrono::DateTime::<chrono::Utc>::from_utc(
//                                 chrono::NaiveDate::from_ymd(2008, 1, 1).and_hms(0, 0, 0),
//                                 chrono::Utc,
//                             )),
//                         )],
//                         expected_count: 3,
//                         validator: |feature: &CityJSONFeature| {
//                             let mut valid_tijdstip = false;
//                             let query_tijdstip = chrono::NaiveDate::from_ymd(2008, 1, 1).and_hms(0, 0, 0);
//                             for co in feature.city_objects.values() {
//                                 if let Some(attrs) = &co.attributes {
//                                     if let Some(val) = attrs.get("tijdstipregistratie") {
//                                         let val_tijdstip =
//                                             chrono::DateTime::parse_from_rfc3339(val.as_str().unwrap())
//                                                 .map_err(|e| eprintln!("Failed to parse datetime: {}", e))
//                                                 .map(|dt| dt.naive_utc())
//                                                 .unwrap_or_else(|_| {
//                                                     chrono::NaiveDateTime::from_timestamp_opt(0, 0).unwrap()
//                                                 });
//                                         if val_tijdstip > query_tijdstip {
//                                             valid_tijdstip = true;
//                                         }
//                                     }
//                                 }
//                             }
//                             valid_tijdstip
//                         },
//                     },
//                 ];

//         for test_case in test_cases {
//             let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
//             let input_file_path = manifest_dir.join("tests/data/small.fcb");

//             let (fcb, stats) = HttpFcbReader::mock_from_file(&input_file_path.to_str().unwrap())
//                 .await
//                 .unwrap();

//             // {
//             //     // The read guard needs to be in a scoped block, else we won't release the lock and the test will hang when
//             //     // the actual FGB client code tries to update the stats.
//             //     let stats = stats.read().unwrap();
//             //     assert_eq!(stats.request_count, 1);
//             //     // This number might change a little if the test data or logic changes, but they should be in the same ballpark.
//             //     assert_eq!(stats.bytes_requested, 12944);
//             // }

//             let query = test_case.query;
//             let mut iter = fcb.select_attr_query(&query).await.unwrap();

//             let mut features = Vec::new();
//             while let Some(feat_buf) = iter.next().await.unwrap() {
//                 let feature = feat_buf.cj_feature()?;
//                 features.push(feature);
//             }
//             assert_eq!(features.len(), test_case.expected_count);

//             for feature in features {
//                 assert!(
//                     (test_case.validator)(&feature),
//                     "Failed to validate feature in test case: {}",
//                     test_case.test_name
//                 );
//             }
//         }

//         // {
//         //     let stats = stats.read().unwrap();

//         //     assert_eq!(stats.request_count, 5);
//         //     assert_eq!(stats.bytes_requested, 2131152);
//         // }
//         Ok(())
//     }
// }

#[cfg(test)]
mod paging_tests {
    //! Paging and attribute queries over HTTP, against the local reader as
    //! the oracle. In the crate for the same reason as the tests above.

    use super::*;
    use crate::attribute::{AttributeSchema, AttributeSchemaMethods};
    use crate::header_writer::HeaderWriterOptions;
    use crate::http_reader::mock_http_range_client::MockHttpRangeClient;
    use crate::{
        read_cityjson_from_reader, AttrQuery, CJType, CJTypeKind, FcbReader, FcbWriter, Float,
        KeyType, Operator,
    };
    use std::io::{BufReader, Cursor};
    use std::path::PathBuf;

    async fn ids(iter: &mut AsyncFeatureIter<MockHttpRangeClient>) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        while let Some(feature) = iter.next().await? {
            ids.push(feature.cj_feature()?.id);
        }
        Ok(ids)
    }

    /// `count` features, the first `shared` of which have `height` 1.
    fn dataset(count: usize, shared: usize) -> tempfile::NamedTempFile {
        let mut input = String::from(
            r#"{"type":"CityJSON","version":"2.0","transform":{"scale":[1.0,1.0,1.0],"translate":[0.0,0.0,0.0]},"CityObjects":{},"vertices":[]}"#,
        );
        input.push('\n');
        for i in 0..count {
            let height = if i < shared { 1.0 } else { i as f64 + 2.0 };
            input.push_str(&format!(
                r#"{{"type":"CityJSONFeature","id":"f{i}","CityObjects":{{"f{i}":{{"type":"Building","attributes":{{"height":{height:?}}},"geometry":[{{"type":"MultiPoint","lod":"1","boundaries":[0]}}]}}}},"vertices":[[{i},{i},0]]}}"#
            ));
            input.push('\n');
        }
        let CJType::Seq(seq) =
            read_cityjson_from_reader(BufReader::new(Cursor::new(input)), CJTypeKind::Seq).unwrap()
        else {
            panic!("a CityJSONSeq input")
        };
        let mut schema = AttributeSchema::new();
        for co in seq.features.iter().flat_map(|f| f.city_objects.values()) {
            schema.add_attributes(co.attributes.as_ref().unwrap());
        }
        let mut writer = FcbWriter::new(
            seq.cj,
            Some(HeaderWriterOptions {
                feature_count: count as u64,
                attribute_indices: Some(vec![("height".into(), None)]),
                ..Default::default()
            }),
            Some(schema),
            None,
        )
        .unwrap();
        for feature in &seq.features {
            writer.add_feature(feature).unwrap();
        }
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writer.write(file.as_file_mut()).unwrap();
        file
    }

    /// A key shared by more features than fit the speculative payload fetch
    /// (32 KiB, 4,095 offsets) still yields every one of them.
    #[tokio::test]
    async fn a_key_shared_by_many_features_is_read_whole() -> Result<()> {
        let file = dataset(6000, 5000);
        let path = file.path().to_str().unwrap();
        for (operator, expected) in [
            (Operator::Eq, 5000),
            (Operator::Le, 5000),
            (Operator::Gt, 1000),
            (Operator::Ge, 6000),
        ] {
            let query = vec![("height".to_string(), operator, KeyType::Float64(Float(1.0)))];
            let mut local = FcbReader::open(BufReader::new(std::fs::File::open(path)?))?
                .select_attr_query(query.clone())?;
            let mut local_ids = Vec::new();
            while let Some(feature) = local.next()? {
                local_ids.push(feature.cur_cj_feature()?.id);
            }
            assert_eq!(local_ids.len(), expected);

            let (reader, _stats) = HttpFcbReader::mock_from_file(path).await?;
            let mut iter = reader.select_attr_query(&query).await?;
            assert_eq!(iter.features_count(), Some(expected));
            assert_eq!(ids(&mut iter).await?, local_ids);
        }
        Ok(())
    }

    /// `count` features of `objects` city objects each. Every city object
    /// carries `height`, 1 in the first `shared` features and elsewhere
    /// `(i * stride) % count + 2`, and a string of `pad` bytes to give the
    /// feature a realistic size.
    fn dataset_scattered(
        count: usize,
        shared: usize,
        objects: usize,
        pad: usize,
        stride: usize,
    ) -> tempfile::NamedTempFile {
        let mut input = String::from(
            r#"{"type":"CityJSON","version":"2.0","transform":{"scale":[1.0,1.0,1.0],"translate":[0.0,0.0,0.0]},"CityObjects":{},"vertices":[]}"#,
        );
        input.push('\n');
        let padding = "x".repeat(pad);
        for i in 0..count {
            let height = if i < shared {
                1.0
            } else {
                ((i * stride) % count) as f64 + 2.0
            };
            let city_objects = (0..objects)
                .map(|o| {
                    format!(
                        r#""f{i}-{o}":{{"type":"Building","attributes":{{"height":{height:?},"pad":"{padding}"}},"geometry":[{{"type":"MultiPoint","lod":"1","boundaries":[0]}}]}}"#
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            input.push_str(&format!(
                r#"{{"type":"CityJSONFeature","id":"f{i}-0","CityObjects":{{{city_objects}}},"vertices":[[{i},{i},0]]}}"#
            ));
            input.push('\n');
        }
        let CJType::Seq(seq) =
            read_cityjson_from_reader(BufReader::new(Cursor::new(input)), CJTypeKind::Seq).unwrap()
        else {
            panic!("a CityJSONSeq input")
        };
        let mut schema = AttributeSchema::new();
        for co in seq.features.iter().flat_map(|f| f.city_objects.values()) {
            schema.add_attributes(co.attributes.as_ref().unwrap());
        }
        let mut writer = FcbWriter::new(
            seq.cj,
            Some(HeaderWriterOptions {
                feature_count: count as u64,
                attribute_indices: Some(vec![("height".into(), None)]),
                ..Default::default()
            }),
            Some(schema),
            None,
        )
        .unwrap();
        for feature in &seq.features {
            writer.add_feature(feature).unwrap();
        }
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writer.write(file.as_file_mut()).unwrap();
        file
    }

    fn local_ids(path: &str, query: &AttrQuery) -> Result<Vec<String>> {
        let mut local = FcbReader::open(BufReader::new(std::fs::File::open(path)?))?
            .select_attr_query(query.clone())?;
        let mut ids = Vec::new();
        while let Some(feature) = local.next()? {
            ids.push(feature.cur_cj_feature()?.id);
        }
        Ok(ids)
    }

    fn height(operator: Operator, value: f64) -> (String, Operator, KeyType) {
        (
            "height".to_string(),
            operator,
            KeyType::Float64(Float(value)),
        )
    }

    /// A range that spans a key shared by more features than fit the
    /// speculative payload fetch yields that key's features and the others
    /// in the range.
    #[tokio::test]
    async fn a_range_spanning_a_heavy_key_is_read_whole() -> Result<()> {
        let file = dataset(6000, 5000);
        let path = file.path().to_str().unwrap();
        // Heights are 1 for the first 5,000 features and `i + 2` after them.
        let query = vec![height(Operator::Ge, 0.5), height(Operator::Le, 5501.5)];
        let expected = local_ids(path, &query)?;
        assert_eq!(expected.len(), 5500);

        let (reader, _stats) = HttpFcbReader::mock_from_file(path).await?;
        let mut iter = reader.select_attr_query(&query).await?;
        assert_eq!(iter.features_count(), Some(5500));
        assert_eq!(ids(&mut iter).await?, expected);
        Ok(())
    }

    /// The index holds an entry per city object, so a feature whose city
    /// objects all match is named several times. It is one hit, and a file
    /// with more matching city objects than features loses none of them.
    #[tokio::test]
    async fn a_feature_matching_in_several_city_objects_is_returned_once() -> Result<()> {
        let file = dataset_scattered(3000, 2000, 3, 0, 1);
        let path = file.path().to_str().unwrap();
        let (reader, _stats) = HttpFcbReader::mock_from_file(path).await?;
        let all = ids(&mut reader.select_all().await?).await?;
        assert_eq!(all.len(), 3000);

        // The writer orders features along the Hilbert curve, so the shared
        // height is found by the feature's number, not its place in the file.
        let number = |id: &String| id[1..id.len() - 2].parse::<usize>().unwrap();
        let (shared, others): (Vec<String>, Vec<String>) =
            all.iter().cloned().partition(|id| number(id) < 2000);
        for (query, expected) in [
            (vec![height(Operator::Eq, 1.0)], &shared),
            (vec![height(Operator::Ge, 1.0)], &all),
            (vec![height(Operator::Gt, 1.0)], &others),
        ] {
            let mut local = FcbReader::open(BufReader::new(std::fs::File::open(path)?))?
                .select_attr_query(query.clone())?;
            assert_eq!(local.features_count(), Some(expected.len()));
            let mut local_ids = Vec::new();
            while let Some(feature) = local.next()? {
                local_ids.push(feature.cur_cj_feature()?.id);
            }
            assert!(&local_ids == expected, "the local reader");

            let mut sequential = FcbReader::open(BufReader::new(std::fs::File::open(path)?))?
                .select_attr_query_seq(query.clone())?;
            assert_eq!(sequential.features_count(), Some(expected.len()));
            let mut sequential_ids = Vec::new();
            while let Some(feature) = sequential.next()? {
                sequential_ids.push(feature.cur_cj_feature()?.id);
            }
            assert!(&sequential_ids == expected, "the sequential reader");

            let (reader, _stats) = HttpFcbReader::mock_from_file(path).await?;
            let mut iter = reader.select_attr_query(&query).await?;
            assert_eq!(iter.features_count(), Some(expected.len()));
            assert!(&ids(&mut iter).await? == expected, "the HTTP reader");
        }
        Ok(())
    }

    /// Matches scattered through the file cost their own bytes, not a
    /// megabyte each: reading them fetches the index and then little more
    /// than the features themselves.
    #[tokio::test]
    async fn scattered_matches_fetch_only_their_features() -> Result<()> {
        // 2 kB features whose heights are a permutation of their positions,
        // so a narrow range of heights names features far apart.
        let file = dataset_scattered(8000, 0, 1, 2000, 7919);
        let path = file.path().to_str().unwrap();
        let query = vec![height(Operator::Ge, 4000.0), height(Operator::Le, 4007.0)];
        let expected = local_ids(path, &query)?;
        assert_eq!(expected.len(), 8);

        let (reader, stats) = HttpFcbReader::mock_from_file(path).await?;
        let mut iter = reader.select_attr_query(&query).await?;
        let (index_requests, index_bytes) = {
            let stats = stats.read().unwrap();
            (stats.request_count, stats.bytes_requested)
        };
        let mut feature_bytes = 0;
        let mut found = Vec::new();
        while let Some(feature) = iter.next().await? {
            feature_bytes += feature.features_buf.len() as u64;
            found.push(feature.cj_feature()?.id);
        }
        assert_eq!(found, expected);
        let stats = stats.read().unwrap();
        // One request for each: the guess at a feature's length covers it.
        assert_eq!(stats.request_count - index_requests, 8);
        let fetched = stats.bytes_requested - index_bytes;
        assert!(fetched >= feature_bytes);
        assert!(fetched <= feature_bytes + 8 * FIRST_FEATURE_SIZE_GUESS as u64);
        Ok(())
    }

    /// A feature longer than the guess is completed with exactly the bytes
    /// it lacks.
    #[tokio::test]
    async fn a_feature_longer_than_the_guess_is_completed() -> Result<()> {
        let file = dataset_scattered(200, 0, 1, 3 * FIRST_FEATURE_SIZE_GUESS, 1);
        let path = file.path().to_str().unwrap();
        let query = vec![height(Operator::Eq, 100.0)];
        let (reader, stats) = HttpFcbReader::mock_from_file(path).await?;
        let mut iter = reader.select_attr_query(&query).await?;
        let (index_requests, index_bytes) = {
            let stats = stats.read().unwrap();
            (stats.request_count, stats.bytes_requested)
        };
        let feature = iter.next().await?.expect("one match");
        let feature_bytes = feature.features_buf.len() as u64;
        assert!(iter.next().await?.is_none());
        let stats = stats.read().unwrap();
        assert_eq!(stats.request_count - index_requests, 2);
        assert_eq!(stats.bytes_requested - index_bytes, feature_bytes);
        Ok(())
    }

    /// Matches close together share requests, the bytes between them
    /// included, and the whole read stays within the file.
    #[tokio::test]
    async fn neighbouring_matches_share_requests() -> Result<()> {
        let file = dataset_scattered(8000, 0, 1, 2000, 1);
        let path = file.path().to_str().unwrap();
        // Every second feature of a run of 400.
        let query = vec![height(Operator::Ge, 4000.0), height(Operator::Le, 4399.0)];
        let expected = local_ids(path, &query)?;
        assert_eq!(expected.len(), 400);

        let (reader, stats) = HttpFcbReader::mock_from_file(path).await?;
        let mut iter = reader.select_attr_query(&query).await?;
        let (index_requests, index_bytes) = {
            let stats = stats.read().unwrap();
            (stats.request_count, stats.bytes_requested)
        };
        let mut feature_bytes = 0;
        let mut found = Vec::new();
        while let Some(feature) = iter.next().await? {
            feature_bytes += feature.features_buf.len() as u64;
            found.push(feature.cj_feature()?.id);
        }
        assert_eq!(found, expected);
        let stats = stats.read().unwrap();
        // The run spans more than one request of the largest size, and the
        // bytes between the matches come with it; nothing is read twice.
        let (first, last) = (found.first().unwrap(), found.last().unwrap());
        assert_ne!(first, last);
        assert!(stats.request_count - index_requests <= 2);
        let fetched = stats.bytes_requested - index_bytes;
        assert!(fetched >= feature_bytes);
        assert!(fetched <= 2 * feature_bytes + COMBINE_REQUEST_THRESHOLD as u64);
        Ok(())
    }

    /// Pages of a full scan, found through the R-tree leaves, are the slices
    /// of `select_all`, and reading a page far into the file does not read the
    /// features before it.
    #[tokio::test]
    async fn full_scan_pages_are_slices_of_select_all() -> Result<()> {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../../conformance/appearance_depths_node8.fcb");
        let small = fixture.to_str().unwrap();
        let file = dataset(6000, 0);
        for (path, limit) in [(small, 5), (file.path().to_str().unwrap(), 2500)] {
            let (reader, _stats) = HttpFcbReader::mock_from_file(path).await?;
            let expected = ids(&mut reader.select_all().await?).await?;
            let mut paged = Vec::new();
            for offset in (0..expected.len() + limit).step_by(limit) {
                let (reader, _stats) = HttpFcbReader::mock_from_file(path).await?;
                let mut iter = reader.select_all_paged(Some(limit), Some(offset)).await?;
                assert_eq!(iter.features_count(), Some(expected.len()));
                paged.extend(ids(&mut iter).await?);
            }
            assert_eq!(paged, expected);
        }

        let path = file.path().to_str().unwrap();
        let (reader, _stats) = HttpFcbReader::mock_from_file(path).await?;
        let expected = ids(&mut reader.select_all().await?).await?;
        let (reader, stats) = HttpFcbReader::mock_from_file(path).await?;
        let mut iter = reader.select_all_paged(Some(1), Some(5999)).await?;
        assert_eq!(ids(&mut iter).await?, expected[5999..]);
        let file_size = std::fs::metadata(path)?.len();
        assert!(stats.read().unwrap().bytes_requested < file_size / 10);
        Ok(())
    }
}
